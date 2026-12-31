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

//! Strict equalities on both sides of a binary join reject the NULL
//! extension. Move them to the join before choosing an access path.

use physical_plan::OperatorKind;
use super::{access, LogicalPlan, PlanCatalog, RelationIndex};
use query::{Expr, JoinKind, Predicate};

/// Only the equality key is read for an existence test. Keep the original
/// slot numbers so a residual comparison can still run on a hash miss or
/// after abandoning a hash table under memory pressure.
pub(super) fn cover_key<C: PlanCatalog>(
    catalog: &C,
    source: &mut physical_plan::Inner<C::Table, C::Index>,
    slots: &[u64],
    columns: &[catalog_types::Column],
    slot: physical_expr::InputSlot,
) -> Result<bool, C::Error> {
    use physical_plan::Inner;
    let Inner::Table(table) = &*source else { return Ok(false) };
    if !catalog.index_scans_enabled() { return Ok(false); }
    let key = *slots.get(slot.0).ok_or(super::Unsupported)?;
    let Some(index) = catalog.covering_index(table, &[key], &[key])?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else { return Ok(false) };
    install_cover::<C>(source, slots, columns, index)
}

pub(super) fn install_cover<C: PlanCatalog>(
    source: &mut physical_plan::Inner<C::Table, C::Index>,
    slots: &[u64],
    columns: &[catalog_types::Column],
    index: super::OrderedIndex<C::Index>,
) -> Result<bool, C::Error> {
    install_scan::<C>(source, slots, columns, super::merge_group::scan(index))
}

pub(super) fn install_scan<C: PlanCatalog>(
    source: &mut physical_plan::Inner<C::Table, C::Index>,
    slots: &[u64],
    columns: &[catalog_types::Column],
    access: physical_plan::ScanAccess<C::Index>,
) -> Result<bool, C::Error> {
    use physical_plan::{Inner, Operator, PhysicalPlan};
    let columns = slots.iter().map(|id| {
        columns.iter().find(|c| c.id == *id).map(|c| c.column_type.clone()).ok_or(super::Unsupported)
    }).collect::<Result<_, _>>()?;
    let plan = PhysicalPlan { root: Operator::draft(OperatorKind::OneRow), output: sql_types::RowLayout::new(columns) };
    let Inner::Table(table) = std::mem::replace(source, Inner::Query(Box::new(plan)))
        else { unreachable!() };
    let Inner::Query(plan) = source else { unreachable!() };
    plan.root = Operator::draft(OperatorKind::Scan { table, access });
    Ok(true)
}

/// In A LEFT JOIN (B LEFT JOIN C), a strict A=B match cannot
/// survive a post-join test for B.key IS NULL. C can neither suppress
/// B nor change whether it matches A. Its multiplicity is immaterial,
/// and all additional null tests on B or C hold on unmatched rows.
pub(super) fn unused_extension(node: &LogicalPlan<'_>, filters: &[Predicate]) -> bool {
    use LogicalPlan::{Join, Scan};
    let Join { left, right, kind: JoinKind::Left, conditions, on_probes, lock: None } = node
        else { return false };
    let Join { left:b, right:c, kind:JoinKind::Left, conditions:extra, on_probes:more, lock:None } = &**right
        else { return false };
    let (Scan { relation: a, lock: None, .. }, Scan { relation: b, lock: None, .. },
         Scan { relation: c, lock: None, .. }, [on], [extension]) =
        (&**left, &**b, &**c, conditions.as_slice(), extra.as_slice()) else { return false };
    if !on_probes.is_empty() || !more.is_empty() || b.0 != a.0+1 || c.0 != b.0+1
        || !extension.is_immutable() || !access::join_equality(extension,*c)
            .is_some_and(|(v,_)| v.relation == *b && v.column_type.sql_type.is_signed_integer()) {
        return false;
    }
    let Some((probe, key)) = access::hash_equality(on, *b) else { return false };
    if probe.relation != *a || !probe.column_type.sql_type.is_signed_integer() { return false; }
    let mut rejects_match = false;
    for p in filters {
        let Predicate::NullTest { row_width: None, operand: Expr::Column(query::ColumnRef::Column(v)), negated:false } = p
            else { return false };
        if v.relation != *b && v.relation != *c { return false; }
        rejects_match |= v.relation == *b && v.catalog_id().is_some_and(|id| id.0 == key);
    }
    rejects_match
}

/// A strict ON equality rejects NULL in its right key. A different
/// column is a witness only when its base constraint is valid for reads
/// and no intervening join can have null-extended its row.
pub(super) fn unmatched_key<C: PlanCatalog>(
    catalog: &C,
    filters: &[Predicate],
    on: &[Predicate],
    right: RelationIndex,
    source: &physical_plan::Inner<C::Table,C::Index>,
    slots: &[u64],
) -> Result<Option<u64>, C::Error> {
    use physical_plan::{Inner, Operator as Node};
    let [Predicate::NullTest { row_width: None, operand: Expr::Column(query::ColumnRef::Column(v)), negated: false }] = filters
        else { return Ok(None) };
    let [equality] = on else { return Ok(None) };
    let Some((outer, key)) = access::hash_equality(equality, right) else { return Ok(None) };
    let Some(id) = v.catalog_id() else { return Ok(None) };
    if v.relation != right || !outer.column_type.sql_type.is_signed_integer() {
        return Ok(None);
    }
    if id.0 == key { return Ok(Some(key)); }
    let Some(slot) = slots.iter().position(|n| *n == id.0) else { return Ok(None) };
    let table = match source {
        Inner::Table(table) => table,
        Inner::Query(plan) => {
            let mut node = &plan.root;
            while let Node { kind: OperatorKind::Join { outer, condition, .. }, .. } = node {
                if condition.left_nulls.is_some() { return Ok(None); }
                node = outer;
            }
            let Node { kind: OperatorKind::Scan {table,..}, .. } = node else { return Ok(None) };
            table
        }
    };
    Ok(catalog.required_input(table,slot)?.then_some(key))
}

/// When an exclusion input contains long runs of the same key, probing
/// a unique build needs only one match bit per preserved row. Estimate a
/// nested left join's fanout before comparing the two hash inputs.
pub(super) fn build_preserved<C: PlanCatalog>(
    catalog: &C, left: &LogicalPlan<'_>, right: &LogicalPlan<'_>, on: &[Predicate],
) -> Result<bool,C::Error> {
    let LogicalPlan::Scan { table: l, .. } = left else { return Ok(false) };
    let [equality] = on else { return Ok(false) };
    let Some((outer, key)) = access::hash_equality(equality,RelationIndex(1)) else { return Ok(false) };
    let Some(id) = outer.catalog_id() else { return Ok(false) };
    let Some(n) = catalog.estimated_rows(l)? else { return Ok(false) };
    let (r,fanout) = match right {
        LogicalPlan::Scan { table, .. } => (table,1.),
        LogicalPlan::Join {left, right, kind: JoinKind::Left, conditions, ..} => {
            let (LogicalPlan::Scan {table:l,..}, LogicalPlan::Scan {table:r,relation,..}, [p]) =
                (&**left,&**right,conditions.as_slice()) else { return Ok(false) };
            let Some((_,k)) = access::hash_equality(p,*relation) else { return Ok(false) };
            let groups = catalog.estimated_groups(r,k)?.unwrap_or(200.).max(1.);
            (l,(catalog.estimated_rows(r)?.unwrap_or(1000.)/groups).max(1.))
        }
        _=>return Ok(false),
    };
    let Some(rows) = catalog.estimated_rows(r)? else { return Ok(false) };
    let duplicates = rows / catalog.estimated_groups(r,key)?.unwrap_or(200.).max(1.);
    Ok(rows*fanout > n || (duplicates > 4. && catalog.estimated_groups(l,id.0)?.is_some_and(|d| d>=n)))
}

pub(super) fn null_extend(left: usize, right: Vec<sql_types::ColumnDesc>) -> physical_plan::Projection {
    use physical_plan::{Projection, ProjectionItem};
    let items = (0..left).map(|i| ProjectionItem::Forward(physical_expr::InputSlot(i)))
        .chain(right.into_iter().map(|column| ProjectionItem::Constant(values::ScalarValue::NULL, column)))
        .collect();
    Projection::from_items(items, 0)
}

pub(super) fn outer<C: PlanCatalog>(
    node: &mut LogicalPlan<'_>,
    filters: &mut Vec<Predicate>,
    catalog: &C,
    first_row: bool,
) -> Result<bool, C::Error> {
    let LogicalPlan::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return Ok(false);
    };
    if !first_row && catalog.join_methods().merge && catalog.sort_enabled()
        && on_probes.is_empty() && matches!(kind, JoinKind::Inner | JoinKind::Left) {
        if let (LogicalPlan::Scan { table:l, relation:li, .. },
                LogicalPlan::Scan { table:r, relation:ri, .. }) = (&**left, &**right) {
            let predicate = match (conditions.as_slice(), filters.as_slice()) {
                ([on], []) => Some(on),
                ([], [filter]) if *kind == JoinKind::Inner => Some(filter),
                _ => None,
            };
            if let Some((outer, inner)) = predicate.and_then(|p|access::join_equality(p,*ri)).filter(|(v,_)| v.relation == *li) {
                if let Some(key) = outer.catalog_id().filter(|_| outer.column_type.sql_type.is_signed_integer()) {
                    return prefer_merge(catalog,l,key.0,r,inner);
                }
            }
        }
    }
    if *kind != JoinKind::Left
        || !on_probes.is_empty()
        || !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        )
    {
        return Ok(false);
    }
    let (
        LogicalPlan::Scan {
            table: l,
            relation: RelationIndex(0),
            ..
        },
        LogicalPlan::Scan {
            table: r,
            relation: RelationIndex(1),
            ..
        },
    ) = (&**left, &**right)
    else {
        return Ok(false);
    };
    let [predicate] = filters.as_slice() else {
        return Ok(false);
    };
    let Some((outer, inner)) = access::join_equality(predicate, RelationIndex(1)) else {
        return Ok(false);
    };
    let Some(key) = outer.catalog_id() else {
        return Ok(false);
    };
    if !outer.column_type.sql_type.is_signed_integer() {
        return Ok(false);
    }
    *kind = JoinKind::Inner;
    *conditions = std::mem::take(filters);
    if first_row || !catalog.join_methods().merge || !catalog.sort_enabled() {
        return Ok(false);
    }
    prefer_merge(catalog, l, key.0, r, inner)
}

pub(super) fn prefer_merge<C: PlanCatalog>(
    catalog: &C, l: &query::RelationRef<'_>, lhs: u64, r: &query::RelationRef<'_>, rhs: u64,
) -> Result<bool, C::Error> {
    // A merge walks duplicate ranges sequentially. Prefer it when a
    // hash lookup would revisit many entries in a bucket for both sides.
    let duplicates = |table, column| -> Result<f32, C::Error> {
        let rows = catalog.estimated_rows(table)?.unwrap_or(1000.);
        let distinct = catalog.estimated_groups(table, column)?.unwrap_or(200.);
        Ok(rows / distinct.max(1.))
    };
    Ok(duplicates(l, lhs)? > 4. && duplicates(r, rhs)? > 4.)
}

/// Find ordered keys without discarding residual ON qualifications.
pub(super) fn preserving_merge(
    conditions: &[Predicate],
    width: usize,
    bindings: &mut super::PhysicalExprBuilder<'_>,
) -> Option<physical_plan::JoinMethod> {
    use physical_plan::JoinMethod;
    use physical_expr::InputSlot;
    fn slots(expr: &Expr, bindings: &mut super::PhysicalExprBuilder<'_>, out: &mut Vec<InputSlot>) -> Option<()> {
        match expr {
            Expr::Coalesce { operands, .. } => {
                for operand in operands {
                    slots(operand, bindings, out)?;
                }
            }
            Expr::Column(_) => out.push(bindings.expression(expr).ok()?.input_slot()?),
            _ => return None,
        }
        Some(())
    }
    let mut keys = Vec::new();
    for predicate in conditions {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = predicate
        else {
            continue;
        };
        if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
            continue;
        }
        let a = left.sql_type()?;
        let b = right.sql_type()?;
        if !(a.is_signed_integer() && b.is_signed_integer()
            || a == b && matches!(a.oid(), sql_types::Oid::TEXT | sql_types::Oid::VARCHAR))
        {
            continue;
        }
        let mut x = Vec::new();
        let mut y = Vec::new();
        if slots(left, bindings, &mut x).is_none()
            || slots(right, bindings, &mut y).is_none()
            || x.is_empty()
            || y.is_empty()
        {
            continue;
        }
        if x[0].0 >= width {
            std::mem::swap(&mut x, &mut y);
        }
        if x.iter().any(|i| i.0 >= width) || y.iter().any(|i| i.0 < width) {
            continue;
        }
        for slot in &mut y {
            slot.0 -= width;
        }
        if x.len() > 1 || y.len() > 1 {
            return Some(JoinMethod::MergeUsing { left: x, right: y });
        }
        keys.push((x[0], y[0]));
    }
    (!keys.is_empty()).then_some(JoinMethod::Merge { keys })
}

/// Replace a cross product with a constant, exactly-one-row input by a
/// projection. Keep the literal slots below any null-extending parent.
pub(super) fn append_constants<T, I>(
    source: &physical_plan::Inner<T, I>,
    width: usize,
) -> Option<physical_plan::Projection> {
    use physical_plan::{Inner, Operator, Projection, ProjectionItem};
    let Inner::Query(plan) = source else {
        return None;
    };
    let Operator { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = &plan.root
    else {
        return None;
    };
    if !matches!(input.as_ref(), Operator { kind: OperatorKind::OneRow, .. })
        || !items
            .iter()
            .all(|i| matches!(i, ProjectionItem::Constant(..)))
    {
        return None;
    }
    let items = (0..width)
        .map(|i| ProjectionItem::Forward(physical_expr::InputSlot(i)))
        .chain(items.iter().cloned())
        .collect();
    Some(Projection::from_items(items, 0))
}

/// A strict comparison between plain columns can safely skip whole
/// partitions. Keep the original join predicate for the selected leaves.
pub(super) fn partition_loop<C: PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    conditions: &[Predicate],
    outer_slots: &[u64],
) -> Result<Option<physical_plan::JoinMethod>, C::Error> {
    use query::{ColumnRef, Comparison::*};
    use sql_types::Oid;
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(left)),
        right: Expr::Column(ColumnRef::Column(right)), operator, ..
    }] = conditions else { return Ok(None) };
    if ![left, right].iter().all(|column|
        matches!(column.column_type.sql_type.oid(), Oid::INT2 | Oid::INT4 | Oid::INT8))
    {
        return Ok(None);
    }
    let Some(comparison @ (Eq | Lt | Le | Gt | Ge)) = access::key_comparison(*operator)
        else { return Ok(None) };
    // Store the operator in inner-key OP outer-value order.
    let (outer, inner, comparison) = match (left.relation.0, right.relation.0) {
        (1, 0) => (right, left, comparison),
        (0, 1) => (left, right, match comparison {
            Lt => Gt, Le => Ge, Gt => Lt, Ge => Le, other => other,
        }),
        _ => return Ok(None),
    };
    let (Some(key), Some(column)) = (outer.catalog_id(), inner.catalog_id())
        else { return Ok(None) };
    let Some(slot) = outer_slots.iter().position(|&id| id == key.0) else { return Ok(None) };
    let ranges = catalog.integer_leaf_ranges(table, column.0)?;
    Ok((!ranges.is_empty()).then_some(physical_plan::JoinMethod::PartitionLoop {
        outer: physical_expr::InputSlot(slot), comparison, ranges,
    }))
}

/// Materialized subtrees expose one row layout for all their relations.
/// Resolve hash keys in the concatenated layout before making them local.
pub(super) fn subtree_key(
    conditions: &[Predicate],
    width: usize,
    bindings: &mut super::PhysicalExprBuilder<'_>,
) -> Option<(physical_expr::InputSlot, physical_expr::InputSlot)> {
    conditions.iter().find_map(|p| {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(query::Comparison::Eq)
            || !left.sql_type()?.is_signed_integer()
            || !right.sql_type()?.is_signed_integer()
            || !matches!((left, right), (Expr::Column(_), Expr::Column(_)))
        {
            return None;
        }
        let mut a = bindings.expression(left).ok()?.input_slot()?;
        let mut b = bindings.expression(right).ok()?.input_slot()?;
        if a.0 >= width {
            std::mem::swap(&mut a, &mut b);
        }
        if a.0 >= width || b.0 < width {
            return None;
        }
        b.0 -= width;
        Some((a, b))
    })
}

/// Estimate repeat scans for small left-join inputs. A single expected
/// probe costs less than buffering the inner scan. Keep unknown cardinality
/// distinct from a singleton; it can still justify materialization.
pub(super) struct ProbeEstimate {
    rows: Option<f32>,
    distinct: Vec<Option<f32>>,
    nonnull: Vec<(u64, f32)>,
}

impl ProbeEstimate {
    pub(super) fn new(rows: Option<f32>, base: usize) -> Self {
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
    pub(super) fn driver_statistics<C: PlanCatalog>(
        &mut self, catalog: &C, table: &query::RelationRef<'_>, filters: &[Predicate],
    ) -> Result<(), C::Error> {
        for p in filters {
            let Predicate::NullTest { row_width: None, operand: Expr::Column(query::ColumnRef::Column(v)), negated: true } = p else { continue };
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
        if let Predicate::NullTest { row_width: None, operand: Expr::Column(query::ColumnRef::Column(v)), negated: true } = p {
            let id = v.catalog_id()?.0;
            return self.nonnull.iter().find(|(key, _)| *key == id && v.relation.0 == 0).map(|(_, s)| *s);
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

    pub(super) fn filter(&mut self, filters: &[Predicate]) {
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

    pub(super) fn extend(&mut self, inner: Option<f32>, conditions: &[Predicate]) -> bool {
        let repeats = self.rows.is_none_or(|n| n > 1.);
        self.distinct.push(inner);
        let outer = self.rows;
        self.rows = outer.zip(inner).map(|(a, b)| a * b);
        self.filter(conditions);
        self.rows = self.rows.zip(outer).map(|(n, a)| n.max(a));
        repeats
    }
}

/// Estimate a projected left join with an outer-only range gate. Each
/// successful gate contributes the full inner scan. Apply the post-join
/// restriction before costing any additional gated scan.
pub(super) fn filtered_fanout<C: PlanCatalog>(
    catalog: &C,
    right: &LogicalPlan<'_>,
) -> Result<Option<f32>, C::Error> {
    let (branch, fanout) = match right {
        LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Left,
            conditions,
            on_probes,
            lock: None,
        } if on_probes.is_empty()
            && matches!(conditions.as_slice(),[p] if super::product::local_filter(p).is_some()) =>
        {
            let LogicalPlan::Scan { table, .. } = &**right else {
                return Ok(None);
            };
            let Some(rows) = catalog.estimated_rows(table)? else {
                return Ok(None);
            };
            (&**left, (rows / 3.).max(1.))
        }
        _ => (right, 1.),
    };
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = branch
    else {
        return Ok(None);
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return Ok(None);
    };
    let LogicalPlan::Filter { input, predicates } = &**input else {
        return Ok(None);
    };
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = &**input
    else {
        return Ok(None);
    };
    let (LogicalPlan::Scan { table: a, .. }, LogicalPlan::Scan { table: b, .. }, [on]) =
        (&**left, &**right, conditions.as_slice())
    else {
        return Ok(None);
    };
    if !on_probes.is_empty() || super::product::local_filter(on) != Some(0) {
        return Ok(None);
    }
    let fraction = match predicates.as_slice() {
        [Predicate::NullTest { negated: false, .. }] => 1. / 200.,
        [Predicate::Compare { operator, .. }]
            if access::key_comparison(*operator) == Some(query::Comparison::Ne) =>
        {
            199. / 200.
        }
        _ => return Ok(None),
    };
    let (Some(a), Some(b)) = (catalog.estimated_rows(a)?, catalog.estimated_rows(b)?) else {
        return Ok(None);
    };
    let rows = (a * (b / 3.).max(1.) * fraction).max(1.);
    Ok(Some(rows * fanout))
}

/// Cost a binary build after applying restrictions that run below the
/// join. Do not let post-join tests on a nullable input shrink its build.
pub(super) fn prefer_left_build<C: PlanCatalog>(
    catalog: &C,
    left: &LogicalPlan<'_>,
    right: &LogicalPlan<'_>,
    kind: JoinKind,
    filters: &[Predicate],
    conditions: &[Predicate],
) -> Result<bool, C::Error> {
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = left
    else {
        return Ok(false);
    };
    let Some(mut outer) = catalog.estimated_rows(table)? else {
        return Ok(false);
    };
    match right {
        LogicalPlan::Scan {
            table: rhs,
            lock: None,
            ..
        } if kind == JoinKind::Inner => {
            let mut restricted = false;
            for p in filters {
                if !access::prefix_filter(p, 1) {
                    continue;
                }
                let Predicate::Compare {
                    left: Expr::Column(query::ColumnRef::Column(v)),
                    operator,
                    right,
                    ..
                } = p
                else {
                    continue;
                };
                if right.depends_on_row() || !p.is_immutable() {
                    continue;
                }
                if access::key_comparison(*operator) == Some(query::Comparison::Eq) {
                    let Some(column) = v.catalog_id() else {
                        continue;
                    };
                    let Some(groups) = catalog.estimated_groups(table, column.0)? else {
                        continue;
                    };
                    outer = (outer / groups.max(1.)).max(1.);
                    restricted = true;
                }
            }
            Ok(restricted && catalog.estimated_rows(rhs)?.is_some_and(|r| outer < r))
        }
        LogicalPlan::Inline {
            lateral: false,
            input,
            ..
        } if kind == JoinKind::Left => {
            // A projected left join has at least its preserved input's
            // cardinality before local restrictions. Use a conservative
            // estimate for expressions with no column statistics.
            let LogicalPlan::Project { input, .. } = input.as_ref() else {
                return Ok(false);
            };
            let mut source = input.as_ref();
            let mut scale = 1.;
            if let LogicalPlan::Filter { input, predicates } = source {
                for p in predicates {
                    let Predicate::Compare { operator, .. } = p else {
                        return Ok(false);
                    };
                    scale *= match access::key_comparison(*operator) {
                        Some(query::Comparison::Eq) => 1. / 200.,
                        Some(query::Comparison::Ne) => 199. / 200.,
                        _ => 1. / 3.,
                    };
                }
                source = input;
            }
            if let LogicalPlan::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions: on,
                on_probes,
                lock: None,
            } = source
            {
                let (
                    LogicalPlan::Scan { table: a, .. },
                    LogicalPlan::Scan { table: b, .. },
                    [test],
                ) = (&**left, &**right, conditions)
                else {
                    return Ok(false);
                };
                if !on.is_empty() || !on_probes.is_empty() {
                    return Ok(false);
                }
                let (Some(a), Some(b)) = (catalog.product_rows(a)?, catalog.product_rows(b)?)
                else {
                    return Ok(false);
                };
                let product = (a * b * scale).max(1.);
                // When sizes are close, a unique build key avoids chains
                // of duplicate matches from a projected cross product.
                if outer < product {
                    return Ok(true);
                }
                let Predicate::Compare {
                    left: Expr::Column(query::ColumnRef::Column(x)),
                    right: Expr::Column(query::ColumnRef::Column(y)),
                    ..
                } = test
                else {
                    return Ok(false);
                };
                let v = if x.relation.0 == 0 { x } else { y };
                let Some(id) = v.catalog_id() else {
                    return Ok(false);
                };
                return Ok(outer <= product * 2.
                    && v.relation.0 == 0
                    && catalog.grouping_key(table, &[id.0])?.is_some());
            }
            let LogicalPlan::Join {
                left,
                kind: JoinKind::Left,
                ..
            } = source
            else {
                return Ok(false);
            };
            let LogicalPlan::Scan { table: rhs, .. } = left.as_ref() else {
                return Ok(false);
            };
            Ok(catalog
                .estimated_rows(rhs)?
                .is_some_and(|r| outer < (r * scale).max(1.)))
        }
        _ => Ok(false),
    }
}

/// A forwarded key remains hashable when the projection also supplies
/// constants. Build from projected rows so null extension covers them too.
pub(super) fn literal_projection<T, I>(node: &physical_plan::Operator<T, I>) -> bool {
    use physical_plan::{Operator as Node, Projection, ProjectionItem};
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = node else { return false };
    matches!(**input, Node { kind: OperatorKind::Scan { .. }, .. })
        && items.iter().all(|item| matches!(item, ProjectionItem::Constant(..) | ProjectionItem::Forward(_)))
        && items.iter().any(|item| matches!(item, ProjectionItem::Constant(..)))
}

/// Projection preserves zero rows, even across a second SELECT with a
/// different target list. Stop at every operator that can add rows.
pub(super) fn empty_result<T, I>(mut node: &physical_plan::Operator<T, I>) -> bool {
    use physical_plan::Operator as Node;
    use physical_expr::PhysicalExprKind as Kind;
    while let Node { kind: OperatorKind::Projection { input, .. }, .. } = node {
        node = input;
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = node else {
        return false;
    };
    let [test] = predicates.as_slice() else {
        return false;
    };
    if !matches!(&**input, Node { kind: OperatorKind::OneRow, .. }) {
        return false;
    }
    let test = match test.kind() {
        Kind::Truth(e) => e,
        _ => test,
    };
    matches!(test.kind(), Kind::Constant(v) if matches!(v.truth(), Ok(values::Truth::False | values::Truth::Unknown)))
}

/// If both sides are constant singleton rows, leave the nullable input
/// as a real row source for subsequent LATERAL references. Output the
/// left constants and forward the right columns in their original slots.
pub(super) fn singleton_prefix<T, I>(
    outer: &physical_plan::Operator<T, I>,
    inner: &physical_plan::Inner<T, I>,
) -> Option<physical_plan::Projection> {
    use physical_plan::{Inner, Operator as Node, Projection, ProjectionItem as Item};
    let Inner::Query(plan) = inner else {
        return None;
    };
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items: right, .. },
    }, .. } = &plan.root
    else {
        return None;
    };
    if !matches!(&**input, Node { kind: OperatorKind::OneRow, .. }) || !right.iter().all(|i| matches!(i, Item::Constant(..))) {
        return None;
    }
    prepend_constants(outer,right.len())
}

/// An inner join with a leading singleton can project that row onto
/// each tuple of its other input, including an empty scan.
pub(super) fn prepend_constants<T,I>(
    outer:&physical_plan::Operator<T,I>,width:usize,
)->Option<physical_plan::Projection>{
    use physical_plan::{Operator as Node, Projection, ProjectionItem as Item};
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    }, .. } = outer else {return None};
    if !matches!(&**input, Node { kind: OperatorKind::OneRow, .. }) || !items.iter().all(|i| matches!(i, Item::Constant(..))) {
        return None;
    }
    let items = items
        .iter()
        .cloned()
        .chain((0..width).map(|i| Item::Forward(physical_expr::InputSlot(i))))
        .collect();
    Some(Projection::from_items(items, 0))
}

/// In (A FULL B) RIGHT C on B.k = C.k an unmatched A has no B.k,
/// so it cannot reach the output. Restrict the proof to a strict built-in
/// comparison between the two base relations, with no residual terms.
pub(super) fn discard_unmatched_prefix(node: &mut LogicalPlan<'_>) {
    let LogicalPlan::Join {
        kind: JoinKind::Right,
        left,
        right,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return;
    };
    if !on_probes.is_empty() {
        return;
    }
    let [Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    }] = conditions.as_slice()
    else {
        return;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return;
    }
    let (Expr::Column(query::ColumnRef::Column(a)), Expr::Column(query::ColumnRef::Column(b))) =
        (a, b)
    else {
        return;
    };
    let LogicalPlan::Scan { relation: c, .. } = right.as_ref() else {
        return;
    };
    let LogicalPlan::Join { right, kind, .. } = left.as_mut() else {
        return;
    };
    let LogicalPlan::Scan {
        relation: middle, ..
    } = right.as_ref()
    else {
        return;
    };
    if *kind == JoinKind::Full
        && ((a.relation == *middle && b.relation == *c)
            || (b.relation == *middle && a.relation == *c))
    {
        *kind = JoinKind::Right;
    }
}

/// Hash all keys when a joined prefix probes an unordered preserved
/// scan. A residual expression requires the regular join recheck path.
pub(super) fn hash_right_prefix(
    predicates: &[Predicate],
    widths: (usize, usize),
    bindings: &mut super::PhysicalExprBuilder<'_>,
) -> Option<physical_plan::JoinMethod> {
    if predicates.is_empty() {
        return None;
    }
    let keys = predicates
        .iter()
        .map(|p| subtree_key(std::slice::from_ref(p), widths.0, bindings))
        .collect::<Option<_>>()?;
    Some(physical_plan::JoinMethod::HashPairs {
        keys,
        build_left: false,
        widths,
    })
}

pub(super) fn is_append(mut input: &LogicalPlan<'_>) -> bool {
    while let LogicalPlan::Project { input: child, .. } = input {
        input = child;
    }
    matches!(input, LogicalPlan::Set { operator: sql_types::query::SetOperator::UnionAll, .. })
}

/// When an inner join cannot match, a single false gate replaces the
/// whole input. A filter or projection above it cannot introduce a row.
/// Stop at null extension, anti joins, aggregation and set operations.
pub(super) fn discard_empty_join<T, I>(
    root: &mut physical_plan::Operator<T, I>,
    observe: impl FnOnce(&std::sync::Arc<physical_expr::PhysicalExpr>, &physical_plan::Operator<T, I>),
) {
    use physical_plan::{Inner, JoinOutput, Operator as Node};
    use physical_expr::{PhysicalExpr, PhysicalExprKind as Kind};
    use std::sync::Arc;

    fn rejects(test: &PhysicalExpr) -> bool {
        let expr = match test.kind() {
            Kind::Truth(e) => e.as_ref(),
            _ => test,
        };
        matches!(expr.kind(), Kind::Constant(v) if matches!(v.truth(), Ok(values::Truth::False)))
    }

    fn proof<T, I>(node: &Node<T, I>) -> Option<&Arc<PhysicalExpr>> {
        match node {
            // A constant false qualification rejects every row, even
            // when the child still contains scans or preserving joins.
            Node { kind: OperatorKind::Filter { input, predicates }, .. } => predicates.iter().find(|test| rejects(test))
                .or_else(|| proof(input)),
            Node { kind: OperatorKind::Projection { input, .. }, .. } => proof(input),
            Node { kind: OperatorKind::Join { outer, inner, condition, .. }, .. }
                if condition.left_nulls.is_none() && matches!(condition.output, JoinOutput::Matches) => {
                condition.predicates.iter().find(|test| rejects(test)).or_else(|| proof(outer)).or_else(|| match inner {
                    Inner::Table(_) => None,
                    Inner::Query(q) => proof(&q.root),
                })
            }
            _ => None,
        }
    }

    if matches!(root, Node { kind: OperatorKind::Join { .. }, .. }) {
        if let Some(test) = proof(root) {
            let predicates = physical_expr::ExpressionGroup::predicates(vec![test.clone()]);
            observe(&predicates[0], root);
            root.kind = OperatorKind::Filter {
                input: Box::new(Node::draft(OperatorKind::OneRow)),
                predicates,
            };
        }
    }
}

/// Conflicting integer equalities cannot both be true for the same
/// immutable expression, including when that expression evaluates to NULL.
pub fn contradiction(tests: &[Predicate]) -> bool {
    if !tests.iter().all(Predicate::is_immutable) {
        return false;
    }
    fn equality(p: &Predicate) -> Option<(&Expr, i64)> {
        let Predicate::Compare {
            operator,
            left,
            right,
            ..
        } = p
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let (expr, value) = match (left, right) {
            (e, Expr::SignedInteger { value, .. }) | (Expr::SignedInteger { value, .. }, e) => {
                (e, *value)
            }
            _ => return None,
        };
        expr.sql_type()?
            .is_signed_integer()
            .then_some((expr, value))
    }

    if tests.iter().any(|p| {
        matches!(p, Predicate::Truth(e) if e.is_null_literal() || matches!(e, Expr::Boolean(false))
            || matches!(e, Expr::Call { function: query::Function::Cast, operands, .. }
                if matches!(operands.as_ref(), [Expr::Null])))
    }) {
        return true;
    }
    // A strict comparison cannot be true when either input is NULL.
    // Only direct columns and built-in comparisons justify the proof.
    for test in tests.iter().take(64) {
        let Predicate::NullTest { row_width: None,
            operand: column @ Expr::Column(query::ColumnRef::Column(_)),
            negated: false,
        } = test
        else {
            continue;
        };
        if tests.iter().any(|p| matches!(p, Predicate::Compare{operator,left,right,..}
            if (left==column || right==column)
                && access::key_comparison(*operator).is_some_and(|op|op!=query::Comparison::NullSafeEq))) {
            return true;
        }
    }
    // Bound the pair comparison work for long conjunctions.
    let mut equalities = Vec::new();
    for (expr, value) in tests.iter().filter_map(equality).take(64) {
        if equalities
            .iter()
            .any(|&(prev, n)| n != value && prev == expr)
        {
            return true;
        }
        equalities.push((expr, value));
    }
    false
}

/// A contradiction empties an inner join. A left join propagates that
/// proof only from its preserved input. Keep the proof local to scans
/// and joins, without crossing aggregates, subqueries, or row locks.
pub(super) fn impossible_branch(node: &LogicalPlan<'_>) -> bool {
    fn empty(node: &LogicalPlan<'_>) -> Option<bool> {
        match node {
            LogicalPlan::Scan { lock: None, .. } => Some(false),
            LogicalPlan::Join {
                left,
                right,
                kind,
                conditions,
                on_probes,
                lock: None,
            } if on_probes.is_empty() && conditions.iter().all(Predicate::is_immutable) => {
                let a = empty(left)?;
                let b = empty(right)?;
                match kind {
                    JoinKind::Inner => Some(a || b || contradiction(conditions)),
                    JoinKind::Left => Some(a),
                    JoinKind::Right => Some(b),
                    JoinKind::Full => Some(a && b),
                    _ => None,
                }
            }
            _ => None,
        }
    }
    empty(node) == Some(true)
}

/// The driver of a left-join subtree survives every match. A restriction
/// referencing that driver alone may therefore run before any extension.
pub(super) fn preserved_restriction(
    mut node: &LogicalPlan<'_>,
    on: &[Predicate],
    relation: usize,
) -> bool {
    if on.is_empty()
        || !on.iter().all(|p| {
            super::product::local_filter(p) == Some(relation)
                && access::prefix_filter(p, relation + 1)
        })
    {
        return false;
    }
    while let LogicalPlan::Join {
        left,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    {
        if !on_probes.is_empty() || !conditions.iter().all(Predicate::is_immutable) {
            return false;
        }
        node = left;
    }
    matches!(node, LogicalPlan::Scan{relation:i,lock:None,..} if i.0==relation)
}
