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
use physical_plan::OperatorKind;
use super::{
    access, input, outer_node, product, shape, ColumnOrigin, LogicalPlan, PhysicalExprBuilder, PlanCatalog,
    ProjectionSpec, Unsupported,
};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    Projection, ProjectionItem,
};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex};
use physical_expr::{InputSlot, PhysicalExpr};
use sql_types::{RowLayout, SqlType};
use std::{collections::BTreeMap, sync::Arc};

pub(super) mod optional;
pub(super) mod nullable;
mod indexed;
pub(super) mod projected;
pub(super) mod propagate;
pub(super) mod preserved;

pub(super) struct Path {
    key: Predicate,
    residual: Predicate,
    filters: Vec<(usize, Predicate)>,
    build: usize,
}

fn join_key(p: &Predicate, i: usize) -> Option<(u64, u64)> {
    let (a, b) = access::hash_equality(p, RelationIndex(i))?;
    if a.relation.0 != 0 || !a.column_type.sql_type.is_signed_integer() {
        return None;
    }
    Some((a.catalog_id()?.0, b))
}

fn connects(p: &Predicate, sides: &[usize]) -> bool {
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

impl Path {
    pub(super) fn choose<C: PlanCatalog>(
        catalog: &C,
        mut node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let methods = catalog.join_methods();
        if !methods.hash || !methods.nested_loop || !spec.group_keys.is_empty() || spec.distinct {
            return Ok(None);
        }
        if !matches!(node, LogicalPlan::Join {left,..} if matches!(&**left, LogicalPlan::Join{..}))
        {
            return Ok(None);
        }
        let mut scans = Vec::new();
        let mut tests = spec.filter.iter().collect::<Vec<_>>();
        loop {
            let (scan, prev) = match node {
                LogicalPlan::Join {
                    left,
                    right,
                    conditions,
                    kind: JoinKind::Inner,
                    lock: None,
                    on_probes,
                } if on_probes.is_empty() && scans.len() < 3 => {
                    tests.extend(conditions);
                    (&**right, Some(&**left))
                }
                LogicalPlan::Scan { .. } => (node, None),
                _ => return Ok(None),
            };
            // PredicatePushDown keeps the original range identities. Cost
            // and bind those terms together with any remaining WHERE tests.
            let scan = if let LogicalPlan::Filter { input, predicates } = scan {
                tests.extend(predicates);
                &**input
            } else {
                scan
            };
            let LogicalPlan::Scan {
                table,
                relation,
                lock: None,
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
            if let Some(i) = product::local_filter(p) {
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
            if join_key(y, 2).is_none() || filters.len() != 2 || !catalog.index_scans_enabled()
                || catalog.locks_rows() || !scans.iter().all(|(_, table)| catalog.can_reorder_scan(table))
            {
                return Ok(None);
            }
            use crate::physical_planner::{cost, join};
            let mut estimates = [0.; 2];
            for i in 1..=2 {
                let Some((_, predicate)) = filters.iter().find(|(side, _)| *side == i) else {
                    return Ok(None);
                };
                if !matches!(predicate, Predicate::Compare { operator, .. }
                    if access::key_comparison(*operator) == Some(Comparison::Eq)) {
                    return Ok(None);
                }
                let Some(rows) = catalog.product_rows(scans[i].1)?.map(f64::from) else {
                    return Ok(None);
                };
                let fraction = join::selectivity(catalog, scans[i].1, predicate, rows)?
                    .unwrap_or(1. / 200.);
                estimates[i - 1] = (rows * fraction).max(1.);
            }
            let fact = scans[0].1;
            let Some(rows) = catalog.product_rows(fact)?.map(f64::from) else {
                return Ok(None);
            };
            // Each pair pays for an index descent and the matching heap
            // rows. Reject a large product before binding either scan.
            let mut distinct = 1.;
            for (test, side) in [(x, 1), (y, 2)] {
                let (key, _) = join_key(test, side).ok_or(Unsupported)?;
                distinct *= catalog.estimated_join_keys(fact, key)?.map(f64::from)
                    .unwrap_or(200.).max(1.);
            }
            let pairs = estimates[0] * estimates[1];
            let lookup = pairs * (1. + (rows / distinct).max(1.)) * catalog.random_page_cost();
            let scan = cost::heap_pages(rows, catalog.estimated_payload(fact)?)
                + rows * (cost::CPU_TUPLE_COST + 2. * cost::CPU_OPERATOR_COST);
            if lookup >= scan {
                return Ok(None);
            }
            if estimates[1] <= estimates[0] {
                std::mem::swap(&mut x, &mut y);
                2
            } else {
                1
            }
        };
        Ok(Some(Self {
            key: x.clone(),
            residual: y.clone(),
            filters,
            build,
        }))
    }

    pub(super) fn build<C: PlanCatalog>(
        self,
        mut node: LogicalPlan<'_>,
        spec: &mut ProjectionSpec<'_>,
        catalog: &mut C,
        parameters: &mut BTreeMap<usize, SqlType>,
    ) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
        let mut leaves = Vec::new();
        while let LogicalPlan::Join { left, right, .. } = node {
            leaves.push(*right);
            node = *left;
        }
        leaves.push(node);
        let mut origins = Vec::new();
        let mut slots = Vec::new();
        let mut sources = Vec::new();
        let mut layouts = Vec::new();
        for leaf in leaves.into_iter().rev() {
            let leaf = match leaf {
                LogicalPlan::Filter { input, .. } => *input,
                leaf => leaf,
            };
            let scan = input(leaf, &[], &[], &[], catalog, parameters)?;
            let mut columns = Vec::new();
            scan.append_columns(&mut columns)?;
            layouts.push(columns);
            sources.push(Some(scan.source));
            slots.push(scan.slots);
            origins.push(scan.origin);
        }
        let mut bind_predicate = |mut predicate: Predicate, order: &[usize]| {
            predicate.substitute_columns(&mut |mut v, _| {
                v.relation = RelationIndex(order.iter().position(|&i| i == v.relation.0)?);
                Some(Expr::Column(ColumnRef::Column(v)))
            });
            let mut l = PhysicalExprBuilder::join(order.iter().map(|&i| slots[i].as_slice()).collect());
            let result = l.predicate(&predicate)?;
            parameters.extend(l.parameter_types());
            Ok::<_, C::Error>(result)
        };
        for (i, p) in self.filters {
            let scan = outer_node(sources[i].take().ok_or(Unsupported)?);
            let filtered = Node::draft(OperatorKind::Filter {
                input: Box::new(scan),
                predicates: physical_expr::ExpressionGroup::predicates(vec![bind_predicate(p, &[i])?]),
            });
            sources[i] = Some(plan(filtered, layouts[i].clone()));
        }
        let lookup = if catalog.index_scans_enabled() {
            if let Some(Inner::Table(table)) = &sources[0] {
                indexed::lookup(
                    catalog,
                    table,
                    &self.key,
                    &self.residual,
                    self.build,
                    &slots,
                )?
            } else {
                None
            }
        } else {
            None
        };
        let mut take = |i: usize| sources[i].take().ok_or(Unsupported);
        let b = self.build;
        let (a_id, b_id) = join_key(&self.key, b).ok_or(Unsupported)?;
        let slot = |i: usize, id: u64| {
            slots[i]
                .iter()
                .position(|&n| n == id)
                .map(InputSlot)
                .ok_or(Unsupported)
        };
        let (root, order) = if let Some(path) = lookup {
            let Inner::Table(table) = take(0)? else {
                return Err(Unsupported.into());
            };
            let (driver, order) = path.apply(table, &mut take, &layouts)?;
            let root = if slots.len() == 4 {
                Node::draft(OperatorKind::Join {
                    outer: Box::new(driver),
                    inner: take(b)?,
                    method: JoinMethod::Hash {
                        outer: vec![InputSlot(
                            slots[2].len() + slots[3].len() + slot(0, a_id)?.0,
                        )],
                        inner: slot(b, b_id)?,
                    },
                    condition: condition(vec![bind_predicate(self.key, &order)?]),
                })
            } else {
                driver
            };
            (root, order)
        } else {
            let hash = Node::draft(OperatorKind::Join {
                outer: Box::new(outer_node(take(0)?)),
                inner: take(b)?,
                method: JoinMethod::Hash {
                    outer: vec![slot(0, a_id)?],
                    inner: slot(b, b_id)?,
                },
                condition: condition(vec![bind_predicate(self.key, &[0, b])?]),
            });
            let (outer, inner, order) = if slots.len() == 4 {
                let small = product(outer_node(take(2)?), take(3)?, vec![]);
                let columns = layouts[0].iter().chain(&layouts[b]).cloned().collect();
                (small, plan(hash, columns), vec![2, 3, 0, b])
            } else {
                (hash, take(3 - b)?, vec![0, b, 3 - b])
            };
            let root = product(outer, inner, vec![bind_predicate(self.residual, &order)?]);
            (root, order)
        };
        let mut starts = vec![0; slots.len()];
        let mut at = 0;
        for i in order {
            starts[i] = at;
            at += slots[i].len();
        }
        let items = starts
            .into_iter()
            .zip(&slots)
            .flat_map(|(i, s)| i..i + s.len())
            .map(|n| ProjectionItem::Forward(InputSlot(n)))
            .collect();
        spec.filter.clear();
        Ok((
            Node::draft(OperatorKind::Projection {
                input: Box::new(root),
                expressions: Projection::from_items(items, 0),
            }),
            slots,
            origins,
        ))
    }
}

fn plan<T, I>(root: Node<T, I>, columns: Vec<sql_types::ColumnDesc>) -> Inner<T, I> {
    Inner::Query(Box::new(PhysicalPlan {
        root,
        output: RowLayout::new(columns),
    }))
}
fn condition<T, I>(predicates: Vec<Arc<PhysicalExpr>>) -> JoinCondition<T, I> {
    JoinCondition {
        reuse: InnerReuse::Scan,
        on_probes: vec![],
        predicates: physical_expr::ExpressionGroup::predicates(predicates),
        output: JoinOutput::Matches,
        left_nulls: None,
        lateral: false,
        parent_width: 0,
    }
}
fn product<T, I>(
    outer: Node<T, I>,
    inner: Inner<T, I>,
    predicates: Vec<Arc<PhysicalExpr>>,
) -> Node<T, I> {
    Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner,
        method: JoinMethod::NestedLoop { probe: None },
        condition: condition(predicates),
    })
}

// After pulling up required projections, a product can have multiple
// fixed integer keys. Apply these restrictions to the scans themselves
// and test comparisons against earlier inputs at the first possible join.
pub(super) fn fixed(mut node: &LogicalPlan<'_>, filters: &[Predicate]) -> bool {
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
            LogicalPlan::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions,
                on_probes,
                lock: None,
            } if conditions.is_empty() && on_probes.is_empty() => (&**right, Some(&**left)),
            LogicalPlan::Scan { .. } => (node, None),
            _ => return false,
        };
        if !matches!(scan,LogicalPlan::Scan{table,lock:None,..} if table.index_hints.is_none() && table.sampling.is_none() && table.snapshot.is_none() && table.partitions.is_none())
        {
            return false;
        }
        count += 1;
        let Some(prev) = prev else { break };
        node = prev;
    }
    count >= 3
}

pub(super) fn build_fixed<C: PlanCatalog>(
    mut node: LogicalPlan<'_>,
    spec: &mut ProjectionSpec<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
    mut restrictions: Option<LoopQuals>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let mut leaves = Vec::new();
    while let LogicalPlan::Join { left, right, .. } = node {
        leaves.push(*right);
        node = *left;
    }
    leaves.push(node);
    let mut origins = Vec::new();
    let mut slots = Vec::new();
    let mut root = None;
    let mut drivers = Vec::new();
    for (i, leaf) in leaves.into_iter().rev().enumerate() {
        let local = match &mut restrictions {
            Some(by_scan) => std::mem::take(&mut by_scan.local[i]),
            None => spec.filter.extract_if(.., |p| product::local_filter(p) == Some(i)).collect(),
        };
        let scan = input(leaf, &[], &[], &[], catalog, parameters)?;
        let mut columns = Vec::new();
        scan.append_columns(&mut columns)?;
        let mut source = scan.source;
        if !local.is_empty() {
            let mut path = outer_node(source);
            if let (true, Node { kind: OperatorKind::Scan { table, access }, .. }) = (
                restrictions.is_none() && catalog.index_scans_enabled(),
                &mut path,
            ) {
                let keys = access::search_keys(&local);
                if let Some((index, key)) = catalog.index(
                    table,
                    |_| true,
                    |id, _| {
                        if !consistent(&local, id) {
                            return None;
                        }
                        access::index_search_key(&keys, id, false)
                    },
                )? {
                    *access = physical_plan::ScanAccess::Secondary { index, key };
                }
            }
            let mut scope = vec![&[][..]; i];
            scope.push(scan.slots.as_slice());
            let mut bindings = PhysicalExprBuilder::join(scope);
            let predicates = local
                .iter()
                .map(|p| bindings.predicate(p))
                .collect::<Result<_, _>>()?;
            parameters.extend(bindings.parameter_types());
            source = plan(
                Node::draft(OperatorKind::Filter {
                    input: Box::new(path),
                    predicates: physical_expr::ExpressionGroup::predicates(predicates),
                }),
                columns.clone(),
            );
        }
        origins.push(scan.origin);
        slots.push(scan.slots);
        // Group unrestricted leading scans around the first restricted
        // scan. Their tuples still drive the nested loop individually.
        if root.is_none()
            && local.is_empty()
            && !spec.filter.iter().any(|p| {
                p.any_child(|e| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==i))
            })
        {
            drivers.push((source, columns));
            continue;
        }
        while let Some((driver, mut prefix)) = drivers.pop() {
            prefix.append(&mut columns);
            columns = prefix;
            source = plan(product(outer_node(driver), source, vec![]), columns.clone());
        }
        root = Some(match root {
            None => outer_node(source),
            Some(outer) => {
                let mut bindings = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
                let predicates = spec
                    .filter
                    .extract_if(.., |p| restrictions.as_ref().is_some_and(|q| q.local.len() == i + 1)
                        || access::prefix_filter(p, i + 1))
                    .map(|p| bindings.predicate(&p))
                    .collect::<Result<_, _>>()?;
                parameters.extend(bindings.parameter_types());
                let mut joined = product(outer, source, predicates);
                if restrictions.as_ref().is_some_and(|q| q.materialize) {
                    if let Node { kind: OperatorKind::Join { condition, .. }, .. } = &mut joined {
                        condition.reuse = InnerReuse::Materialize;
                    }
                }
                joined
            }
        });
    }
    Ok((root.ok_or(Unsupported)?, slots, origins))
}

// Intersect the signed bounds before selecting a point. If no point
// satisfies every bound on that key, leave evaluation to the scan.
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

/// Simple column null checks have no operator evaluation cost. Test
/// them first, preserving source order among equal-cost restrictions.
pub fn order_scan_filters(filters: &mut [Predicate]) {
    if filters.iter().all(Predicate::is_immutable) {
        filters.sort_by_key(|p| {
            !matches!(
                p,
                Predicate::NullTest {
                    operand: Expr::Column(ColumnRef::Column(_)),
                    ..
                }
            )
        });
    }
}

/// Local restrictions and one strict comparison per nested loop.
pub(super) struct LoopQuals {
    pub local: Vec<Vec<Predicate>>,
    pub joins: Vec<Predicate>,
    pub reverse: bool,
    pub materialize: bool,
}

impl LoopQuals {
    pub fn split(count: usize, tests: &[Predicate]) -> Option<Self> {
        if count == 3 {
            if let [point, edge @ Predicate::Compare {
                left: Expr::Column(ColumnRef::Column(a)), right: Expr::Column(ColumnRef::Column(b)), operator, ..
            }] = tests {
                // The first scan is independent. The restricted middle
                // scan and its unfiltered peer share one join predicate.
                if product::local_filter(point) == Some(1)
                    && matches!(point, Predicate::Compare{operator,..} if access::key_comparison(*operator)==Some(Comparison::Eq))
                    && matches!((a.relation.0,b.relation.0), (1,2)|(2,1))
                    && matches!(access::key_comparison(*operator), Some(Comparison::Ne|Comparison::Lt|Comparison::Le|Comparison::Gt|Comparison::Ge))
                {
                    return Some(Self { local:vec![vec![],vec![point.clone()],vec![]],
                        joins:vec![edge.clone()], reverse:false, materialize:false });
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
            product::local_filter(p).is_some()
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
            && local[0].iter().all(|p| matches!(p, Predicate::NullTest { .. }))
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

// Without a replay buffer the inner scan restarts for each qualifying
// driver row. Prefer a selective point test over a range as the driver
// of an uncorrelated product count. Keep all other join orders intact.
fn point_driver<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
    catalog: &C,
) -> Result<Option<LoopQuals>, C::Error> {
    let LogicalPlan::Join {
        left, right, kind: JoinKind::Inner, conditions, on_probes, lock: None,
    } = node else { return Ok(None) };
    let (LogicalPlan::Scan {table: a, lock: None, ..}, LogicalPlan::Scan {table: b, lock: None, ..}) =
        (&**left, &**right) else { return Ok(None) };
    if !conditions.is_empty() || !on_probes.is_empty() || catalog.locks_rows()
        || !super::multiplicity::cardinality_only(spec) || spec.filter.len() != 2
        || [a,b].iter().any(|t| t.id == catalog_types::Oid::INVALID || t.sampling.is_some()
            || t.snapshot.is_some() || t.partitions.is_some() || t.index_hints.is_some())
    {
        return Ok(None);
    }
    let Some(range) = spec.filter.iter().find(|p| access::can_prefilter(p, RelationIndex(0)))
    else { return Ok(None) };
    let Some(point) = spec.filter.iter().find(|p| access::can_prefilter(p, RelationIndex(1)))
    else { return Ok(None) };
    let Predicate::Compare { operator, .. } = range else { return Ok(None) };
    if !matches!(access::key_comparison(*operator),
        Some(Comparison::Lt | Comparison::Gt | Comparison::Le | Comparison::Ge))
    {
        return Ok(None);
    }
    let Predicate::Compare { operator, left, right, .. } = point else { return Ok(None) };
    if access::key_comparison(*operator) != Some(Comparison::Eq) { return Ok(None); }
    let column = match (left, right) {
        (Expr::Column(ColumnRef::Column(key)), _) | (_, Expr::Column(ColumnRef::Column(key))) =>
            key.catalog_id(),
        _ => None,
    };
    let Some(column) = column else { return Ok(None) };
    let (Some(left_rows), Some(right_rows), Some(keys)) = (
        catalog.analyzed_rows(a)?, catalog.analyzed_rows(b)?, catalog.estimated_join_keys(b, column.0)?,
    ) else { return Ok(None) };
    // Include the driver scan itself. Estimate the range as in ProbeEstimate.
    let forward = left_rows + (left_rows / 3.).max(1.) * right_rows;
    let reversed = right_rows + (right_rows / keys.max(1.)).max(1.) * left_rows;
    if reversed >= forward || !catalog.can_reorder_scan(a) || !catalog.can_reorder_scan(b) {
        return Ok(None);
    }
    Ok(Some(LoopQuals {
        local: vec![vec![], vec![point.clone()]],
        joins: vec![range.clone()],
        reverse: true,
        materialize: false,
    }))
}

pub(super) fn small_loops<C: PlanCatalog>(
    mut node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
    catalog: &C,
) -> Result<Option<LoopQuals>, C::Error> {
    let methods = catalog.join_methods();
    if !methods.materialize && methods.nested_loop {
        if let Some(quals) = point_driver(node, spec, catalog)? {
            return Ok(Some(quals));
        }
    }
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
    let prefixed = spec.filter.len() == 2 && LoopQuals::split(3, &spec.filter).is_some();
    let mut count = 0;
    let mut identity = None;
    loop {
        let (scan, prev) = match node {
            LogicalPlan::Join {
                left,
                right,
                kind: JoinKind::Inner,
                conditions,
                on_probes,
                lock: None,
            } if conditions.is_empty() && on_probes.is_empty() => (&**right, Some(&**left)),
            LogicalPlan::Scan { .. } => (node, None),
            _ => return Ok(None),
        };
        let LogicalPlan::Scan {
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
        if count == 0 && !catalog.estimated_rows(table)?.is_some_and(super::scan_cost::cheap_rescan) {
            return Ok(None);
        }
        count += 1;
        let Some(next) = prev else { break };
        node = next;
    }
    Ok(LoopQuals::split(count, &spec.filter))
}
