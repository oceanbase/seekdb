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

//! Form a small independent product before a multi-relation qualification,
//! or join a fact table to its most selective dimension first. Preserve
//! logical column order with a final permutation, including hidden slots.
use super::Requirements;
use crate::physical_planner::join::hash::local_filter;
use crate::{LogicalOperator, Statistics, Unsupported, access};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::Oid;

pub(super) fn scan_at(node: &LogicalOperator<'_>, index: usize) -> bool {
    crate::logical_plan::logical_scan(node).is_some_and(|(relation, _)| relation.0 == index)
}

#[derive(Clone)]
pub struct Dimensions {
    pub lookup: Option<super::DimensionLookup>,
    pub key: Predicate,
    pub residual: Predicate,
    pub filters: Vec<(usize, Predicate)>,
    pub build: usize,
}

pub fn join_key(p: &Predicate, i: usize) -> Option<(u64, u64)> {
    let (a, b) = access::hash_equality(p, RelationIndex(i))?;
    if a.relation.0 != 0 || !a.column_type.sql_type.is_signed_integer() {
        return None;
    }
    Some((a.catalog_id()?.0, b))
}

pub(super) fn connects(p: &Predicate, sides: &[usize]) -> bool {
    let mut found = vec![false; sides.len()];
    let mut invalid = false;
    p.clone().substitute_columns(&mut |v, level| {
        if let Some(i) = sides
            .iter()
            .position(|side| *side == v.relation.0 && level == 0 && v.catalog_id().is_some())
        {
            found[i] = true;
        } else {
            invalid = true;
        }
        None
    });
    !invalid && found.into_iter().all(|f| f)
}

impl Dimensions {
    pub(super) fn choose<C: Statistics>(
        catalog: &mut C,
        mut node: &LogicalOperator<'_>,
        spec: &Requirements<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let methods = catalog.join_methods();
        if !methods.hash || !methods.nested_loop || !spec.group_keys.is_empty() || spec.distinct {
            return Ok(None);
        }
        if !matches!(node, LogicalOperator::Join {left,..} if matches!(&**left, LogicalOperator::Join{..}))
        {
            return Ok(None);
        }
        let mut scans = Vec::new();
        let mut tests = spec.filter.iter().collect::<Vec<_>>();
        loop {
            let (scan, prev) = match node {
                LogicalOperator::Join {
                    left,
                    right,
                    conditions,
                    kind: JoinKind::Inner,
                    lock: None,
                    on_probes,
                    ..
                } if on_probes.is_empty() && scans.len() < 3 => {
                    tests.extend(conditions);
                    (&**right, Some(&**left))
                }
                LogicalOperator::Scan { .. } => (node, None),
                _ => return Ok(None),
            };
            let LogicalOperator::Scan {
                table,
                relation,
                lock: None,
                ..
            } = scan
            else {
                return Ok(None);
            };
            if table.index_hints.is_some()
                || table.sampling.is_some()
                || table.snapshot.is_some()
                || table.partitions.is_some()
            {
                return Ok(None);
            }
            scans.push((relation.0, table));
            let Some(prev) = prev else { break };
            node = prev;
        }
        scans.reverse();
        if scans.len() < 3
            || tests.len() < 2
            || !scans.iter().enumerate().all(|(i, (n, _))| i == *n)
            || !tests.iter().all(|p| p.is_immutable())
        {
            return Ok(None);
        }
        let mut filters = Vec::new();
        tests.retain(|p| {
            if let Some(i) = local_filter(p) {
                filters.push((i, (*p).clone()));
                false
            } else {
                true
            }
        });
        let [mut x, mut y] = tests.as_slice() else {
            return Ok(None);
        };
        if join_key(x, 1).is_none() {
            std::mem::swap(&mut x, &mut y);
        }
        if join_key(x, 1).is_none() {
            return Ok(None);
        }
        let build = if scans.len() == 4 {
            // A ternary clause cannot be evaluated by either dimension
            // alone. Drive the independent join once per estimated pair.
            if !filters.is_empty() || !connects(y, &[0, 2, 3]) {
                return Ok(None);
            }
            for (_, table) in &scans[2..] {
                if catalog.product_rows(table)?.is_none_or(|n| n > 1.) {
                    return Ok(None);
                }
            }
            1
        } else {
            if join_key(y, 2).is_none() || filters.len() != 2 {
                return Ok(None);
            }
            let mut estimates = [0.; 2];
            for i in 1..=2 {
                let restricted = filters.iter().any(|(side,p)| {
                    *side==i && matches!(p,Predicate::Compare{operator,..} if operator.operation()==Some(Comparison::Eq))
                });
                if !restricted {
                    return Ok(None);
                }
                let Some(rows) = catalog.product_rows(scans[i].1)? else {
                    return Ok(None);
                };
                // Default equality selectivity without a histogram.
                estimates[i - 1] = rows / 200.;
            }
            if estimates[0].max(estimates[1]).round() > 1.
                || catalog.product_rows(scans[0].1)?.is_none_or(|n| n <= 1.)
            {
                return Ok(None);
            }
            if estimates[1] <= estimates[0] {
                std::mem::swap(&mut x, &mut y);
                2
            } else {
                1
            }
        };
        let lookup = if filters.iter().any(|(i, _)| *i == 0) {
            None
        } else {
            super::indexed::select(catalog, scans[0].1, x, y, build, scans.len())?
        };
        Ok(Some(Self {
            lookup,
            key: x.clone(),
            residual: y.clone(),
            filters,
            build,
        }))
    }
}

pub(super) fn fixed(mut node: &LogicalOperator<'_>, filters: &[Predicate]) -> bool {
    if filters.len() < 3 {
        return false;
    }
    let mut fixed = std::collections::BTreeSet::new();
    for p in filters {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right,
            operator,
            ..
        } = p
        else {
            return false;
        };
        if !operator.is_immutable() || v.catalog_id().is_none() {
            return false;
        }
        match right {
            Expr::SignedInteger { .. } if v.column_type.sql_type.is_signed_integer() => {
                if operator.operation() == Some(Comparison::Eq) {
                    fixed.insert(v.relation.0);
                }
            }
            Expr::Column(ColumnRef::Column(w))
                if w.catalog_id().is_some() && w.relation != v.relation => {}
            _ => return false,
        }
    }
    if fixed.len() < 2 {
        return false;
    }
    let mut count = 0;
    loop {
        let (scan, prev) = match node {
            LogicalOperator::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions,
                on_probes,
                lock: None,
                ..
            } if conditions.is_empty() && on_probes.is_empty() => (&**right, Some(&**left)),
            LogicalOperator::Scan { .. } => (node, None),
            _ => return false,
        };
        if !matches!(scan,LogicalOperator::Scan{table,lock:None,..} if table.index_hints.is_none() && table.sampling.is_none() && table.snapshot.is_none() && table.partitions.is_none())
        {
            return false;
        }
        count += 1;
        let Some(prev) = prev else { break };
        node = prev;
    }
    count >= 3
}

fn consistent(local: &[Predicate], key: u64) -> bool {
    let mut low = i64::MIN;
    let mut high = i64::MAX;
    for p in local {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { value, .. },
            operator,
            ..
        } = p
        else {
            return false;
        };
        if v.catalog_id() != Some(query::CatalogColumnId(key)) {
            continue;
        }
        match operator.operation() {
            Some(Comparison::Eq) => {
                low = low.max(*value);
                high = high.min(*value);
            }
            Some(Comparison::Lt) if *value > i64::MIN => high = high.min(value - 1),
            Some(Comparison::Le) => high = high.min(*value),
            Some(Comparison::Gt) if *value < i64::MAX => low = low.max(value + 1),
            Some(Comparison::Ge) => low = low.max(*value),
            _ => return false,
        }
    }
    low == high
}

use crate::logical_optimizer::order_scan_filters;

/// Local restrictions and one strict comparison per nested loop.
#[derive(Clone)]
pub struct LoopQuals {
    pub local: Vec<Vec<Predicate>>,
    pub joins: Vec<Predicate>,
    pub reverse: bool,
    pub materialize: bool,
}

impl LoopQuals {
    pub fn split(count: usize, tests: &[Predicate]) -> Option<Self> {
        if count == 3 {
            if let [
                point,
                edge @ Predicate::Compare {
                    left: Expr::Column(ColumnRef::Column(a)),
                    right: Expr::Column(ColumnRef::Column(b)),
                    operator,
                    ..
                },
            ] = tests
            {
                // The first scan is independent. The restricted middle
                // scan and its unfiltered peer share one join predicate.
                if local_filter(point) == Some(1)
                    && matches!(point, Predicate::Compare{operator,..} if access::key_comparison(*operator)==Some(Comparison::Eq))
                    && matches!((a.relation.0, b.relation.0), (1, 2) | (2, 1))
                    && matches!(
                        access::key_comparison(*operator),
                        Some(
                            Comparison::Ne
                                | Comparison::Lt
                                | Comparison::Le
                                | Comparison::Gt
                                | Comparison::Ge
                        )
                    )
                {
                    return Some(Self {
                        local: vec![vec![], vec![point.clone()], vec![]],
                        joins: vec![edge.clone()],
                        reverse: false,
                        materialize: false,
                    });
                }
            }
        }
        if !(2..=16).contains(&count) || tests.len() < count {
            return None;
        }
        let mut local = vec![Vec::new(); count];
        let mut edges = vec![None; count - 1];
        let mut residuals = Vec::new();
        for test in tests {
            if count == 2
                && matches!(
                    test,
                    Predicate::Logical {
                        operator: query::LogicalOperator::Or,
                        ..
                    }
                )
                && test.is_immutable()
            {
                residuals.push(test.clone());
                continue;
            }
            if let Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)),
                right: Expr::Column(ColumnRef::Column(b)),
                operator,
                ..
            } = test
            {
                if a.relation != b.relation {
                    let pos = a.relation.0.max(b.relation.0);
                    if !(count == 2
                        && a.column_type.sql_type == b.column_type.sql_type
                        && a.column_type.sql_type.is_signed_integer()
                        && matches!(
                            access::key_comparison(*operator),
                            Some(
                                Comparison::Ne
                                    | Comparison::Gt
                                    | Comparison::Lt
                                    | Comparison::Le
                                    | Comparison::Ge
                            )
                        ))
                    {
                        access::join_equality(test, RelationIndex(pos))?;
                    }
                    if edges.get_mut(pos - 1)?.replace(test.clone()).is_some() {
                        return None;
                    }
                    continue;
                }
            }
            fn collect(e: &Expr, side: &mut Option<usize>) -> bool {
                match e {
                    Expr::Column(ColumnRef::Column(v)) => {
                        side.replace(v.relation.0).is_none_or(|n| n == v.relation.0)
                    }
                    Expr::Column(_)
                    | Expr::OuterColumn { .. }
                    | Expr::Subquery { .. }
                    | Expr::OutputRef { .. } => false,
                    _ => !e.any_child(|c| !collect(c, side)),
                }
            }
            let mut side = None;
            if !matches!(test, Predicate::Compare { .. } | Predicate::NullTest { .. })
                || test.any_child(|e| !collect(e, &mut side))
            {
                return None;
            }
            local.get_mut(side?)?.push(test.clone());
        }
        // A point restriction is the best driver. If neither input has a
        // point, keep the smaller restricted scan in the reusable buffer.
        let mut reverse = false;
        let mut materialize = false;
        let point = |p: &Predicate| {
            local_filter(p).is_some()
                && matches!(p,Predicate::Compare{operator,..} if access::key_comparison(*operator)==Some(Comparison::Eq))
        };
        if local.iter().any(Vec::is_empty) {
            if count != 2 || local.iter().flatten().any(|p| !p.is_immutable()) {
                return None;
            }
            let left = local[0].iter().any(point);
            let right = local[1].iter().any(point);
            materialize = !left && !right;
            reverse = right || (materialize && !local[0].is_empty());
        } else if count == 2
            && local[0]
                .iter()
                .all(|p| matches!(p, Predicate::NullTest { .. }))
            && local[1].iter().any(point)
            && local.iter().flatten().all(Predicate::is_immutable)
        {
            reverse = true;
        }
        // Use the same comparison direction for equal constant keys on
        // repeated scans. Keep volatile qualifications in their own order.
        if local.iter().flatten().all(Predicate::is_immutable) {
            for i in 1..count {
                let (earlier, rest) = local.split_at_mut(i);
                let current = &mut rest[0];
                let mut common = 0;
                for j in 0..current.len() {
                    let Predicate::Compare {
                        left,
                        right,
                        operator,
                        ..
                    } = &mut current[j]
                    else {
                        continue;
                    };
                    let (Expr::SignedInteger { .. }, Expr::Column(ColumnRef::Column(v))) =
                        (&*left, &*right)
                    else {
                        continue;
                    };
                    if access::key_comparison(*operator) != Some(Comparison::Eq)
                        || left.sql_type() != right.sql_type()
                    {
                        continue;
                    }
                    if earlier.iter().flatten().any(|test|matches!(test,
                        Predicate::Compare{left:Expr::Column(ColumnRef::Column(other)),right:value,operator:op,..}
                        if other.identity==v.identity && *op==*operator && value==left)) {
                        std::mem::swap(left,right);
                        current[common..=j].rotate_right(1);
                        common+=1;
                    }
                }
            }
        }
        let mut joins = edges.into_iter().collect::<Option<Vec<_>>>()?;
        // For a strict integer equality a=b at a scan, use the first
        // member also for comparisons with later scans. NULL rows have
        // already been rejected before the join.
        for edge in &mut joins {
            let Predicate::Compare { left, right, .. } = edge else {
                return None;
            };
            let (Expr::Column(ColumnRef::Column(a)), Expr::Column(ColumnRef::Column(b))) =
                (&*left, &*right)
            else {
                return None;
            };
            let outer = if a.relation.0 < b.relation.0 {
                left
            } else {
                right
            };
            let Expr::Column(ColumnRef::Column(v)) = &*outer else {
                return None;
            };
            for p in &local[v.relation.0] {
                if let Predicate::Compare {
                    left: l @ Expr::Column(_),
                    right: r,
                    operator,
                    ..
                } = p
                {
                    if r == outer
                        && l.sql_type() == r.sql_type()
                        && l.sql_type()?.is_signed_integer()
                        && access::key_comparison(*operator) == Some(Comparison::Eq)
                    {
                        *outer = l.clone();
                        break;
                    }
                }
            }
        }
        for tests in &mut local {
            order_scan_filters(tests);
        }
        joins.extend(residuals);
        Some(Self {
            local,
            joins,
            reverse,
            materialize,
        })
    }
}

pub(super) fn small_loops<C: Statistics>(
    mut node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
    catalog: &C,
) -> Result<Option<LoopQuals>, C::Error> {
    let methods = catalog.join_methods();
    if spec.filter.len() < 2
        || methods.hash
        || methods.merge
        || !methods.nested_loop
        || !catalog.seqscan_enabled()
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || spec.distinct
    {
        return Ok(None);
    }
    let prefixed = spec.filter.len() == 2 && LoopQuals::split(3, spec.filter).is_some();
    let mut count = 0;
    let mut identity = None;
    loop {
        let (scan, prev) = match node {
            LogicalOperator::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions,
                on_probes,
                lock: None,
                ..
            } if conditions.is_empty() && on_probes.is_empty() => (&**right, Some(&**left)),
            LogicalOperator::Scan { .. } => (node, None),
            _ => return Ok(None),
        };
        let LogicalOperator::Scan {
            table, lock: None, ..
        } = scan
        else {
            return Ok(None);
        };
        let id = (table.id, table.version, table.only);
        if table.id == catalog_types::Oid::INVALID
            || table.sampling.is_some()
            || table.snapshot.is_some()
            || table.partitions.is_some()
            || table.index_hints.is_some()
            || identity.replace(id).is_some_and(|old| old != id) && !(prefixed && count == 2)
        {
            return Ok(None);
        }
        if count == 0
            && !catalog
                .estimated_rows(table)?
                .is_some_and(crate::physical_planner::cost::cheap_rescan)
        {
            return Ok(None);
        }
        count += 1;
        let Some(next) = prev else { break };
        node = next;
    }
    Ok(LoopQuals::split(count, spec.filter))
}

fn restriction(p: &Predicate, range: usize) -> bool {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return false;
    };
    let local = |e: &Expr| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==range);
    let constant = |e: &Expr| !e.depends_on_row() && !e.references_outer() && !e.uses_parameter();
    p.is_immutable()
        && access::key_comparison(*operator) == Some(Comparison::Eq)
        && ((local(left) && constant(right)) || (local(right) && constant(left)))
}

pub(super) fn optional(mut node: &LogicalOperator<'_>) -> bool {
    for (index, expected) in [
        (3, JoinKind::Left),
        (2, JoinKind::Right),
        (1, JoinKind::Inner),
    ] {
        let LogicalOperator::Join {
            left,
            right,
            kind,
            on_probes,
            conditions,
            lock: None,
            ..
        } = node
        else {
            return false;
        };
        let [test] = conditions.as_slice() else {
            return false;
        };
        if !on_probes.is_empty() || *kind != expected || !scan_at(right, index) {
            return false;
        }
        let safe = match expected {
            JoinKind::Left => access::hash_equality(test, RelationIndex(index))
                .is_some_and(|(v, _)| v.relation.0 == 1),
            JoinKind::Right => restriction(test, 0),
            JoinKind::Inner => restriction(test, 1),
            _ => false,
        };
        if !safe {
            return false;
        }
        node = left;
    }
    scan_at(node, 0)
}

/// Each fixed dimension can use a different index. All predicates are
/// rechecked, including inequalities used to derive a singleton.
#[derive(Clone)]
pub struct Fixed {
    pub indexes: Vec<Option<(Oid, values::ScalarValue)>>,
}
pub(super) fn fixed_access<C: Statistics>(
    mut node: &LogicalOperator<'_>,
    filters: &[Predicate],
    catalog: &mut C,
) -> Result<Fixed, C::Error> {
    let mut scans = vec![];
    while let LogicalOperator::Join { left, right, .. } = node {
        scans.push(right.as_ref());
        node = left;
    }
    scans.push(node);
    let mut indexes = Vec::with_capacity(scans.len());
    for (relation, source) in scans.into_iter().rev().enumerate() {
        let LogicalOperator::Scan { table, .. } = source else {
            return Err(Unsupported.into());
        };
        let local = filters
            .iter()
            .filter(|p| local_filter(p) == Some(relation))
            .cloned()
            .collect::<Vec<_>>();
        indexes.push(if !local.is_empty() && catalog.index_scans_enabled() {
            catalog.prepare_access(table, &local)?;
            let keys = access::search_keys(&local);
            catalog.index_access(
                table,
                |_| true,
                |id, _| {
                    if !consistent(&local, id) {
                        return None;
                    }
                    access::equality_key(&keys, id)
                },
            )?
        } else {
            None
        });
    }
    Ok(Fixed { indexes })
}
