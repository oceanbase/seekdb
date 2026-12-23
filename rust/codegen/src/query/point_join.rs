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

//! Propagate a fixed integer along left joins of unique keys. A point
//! bound is only a necessary condition on a nullable input. If its
//! predecessor can be null-extended, keep the join equality as well.
use super::{
    access, input, outer_node, ColumnOrigin, LogicalPlan, PlanCatalog, ProjectionSpec, Unsupported,
};
use executor::plan::{
    HeapFetch, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput,
    PhysicalNode as Node, PhysicalPlan, ScanAccess, TupleSearch,
};
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationRef};
use scalar::{InputSlot, PhysicalExpr, PhysicalExprKind, ScalarValue};
use sql_types::{Oid, RowLayout, SqlType};
use std::collections::BTreeMap;

pub(super) struct Chain {
    kind: JoinKind,
    ids: Vec<u64>,
    seed: usize,
    value: i64,
}

fn key(expr: &Expr) -> Option<(usize, u64)> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    if v.column_type.sql_type.builtin() != Some(Oid::INT4) {
        return None;
    }
    Some((v.relation.0, v.catalog_id()?.0))
}

#[derive(Default)]
struct Proof<'a, 'sql> {
    scans: Vec<&'a RelationRef<'sql>>,
    keys: BTreeMap<usize, u64>,
    seed: Option<(usize, i64)>,
}

impl<'a, 'sql> Proof<'a, 'sql> {
    fn bind(&mut self, expr: &Expr) -> Option<usize> {
        let (i, id) = key(expr)?;
        if *self.keys.entry(i).or_insert(id) != id {
            return None;
        }
        Some(i)
    }
    fn constant(&mut self, p: &Predicate, side: usize) -> Option<()> {
        let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        else {
            return None;
        };
        if self.seed.is_some() || access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let (column, value) = match (left, right) {
            (e, Expr::SignedInteger { value, .. }) | (Expr::SignedInteger { value, .. }, e) => {
                (e, *value)
            }
            _ => return None,
        };
        if self.bind(column)? != side || i32::try_from(value).is_err() {
            return None;
        }
        self.seed = Some((side, value));
        Some(())
    }
    // In-order traversal is valid for strict, adjacent equalities. A
    // missing predecessor cannot match any later point, even if present.
    fn visit(&mut self, node: &'a LogicalPlan<'sql>) -> Option<()> {
        match node {
            LogicalPlan::Scan {
                table,
                relation,
                lock: None,
            } if relation.0 == self.scans.len()
                && table.sampling.is_none()
                && table.index_hints.is_none() =>
            {
                self.scans.push(table)
            }
            LogicalPlan::Join {
                left,
                right,
                kind: JoinKind::Left,
                conditions,
                on_probes,
                lock: None,
            } if on_probes.is_empty() => {
                self.visit(left)?;
                let next = self.scans.len();
                let mut linked = false;
                for p in conditions {
                    let Predicate::Compare {
                        left,
                        right,
                        operator,
                        ..
                    } = p
                    else {
                        return None;
                    };
                    if access::key_comparison(*operator) != Some(Comparison::Eq) {
                        return None;
                    }
                    if next == 1 && (key(left).is_none() || key(right).is_none()) {
                        self.constant(p, 1)?;
                        continue;
                    }
                    let a = self.bind(left)?;
                    let b = self.bind(right)?;
                    if linked || a.min(b) != next - 1 || a.max(b) != next {
                        return None;
                    }
                    linked = true;
                }
                if !linked {
                    return None;
                }
                self.visit(right)?;
            }
            _ => return None,
        }
        Some(())
    }
}

fn proof<'a, 'sql>(
    plan: &'a LogicalPlan<'sql>,
    spec: &ProjectionSpec<'_>,
) -> Option<Proof<'a, 'sql>> {
    if !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || spec.filter.len() > 1
    {
        return None;
    }
    let mut proof = Proof::default();
    proof.visit(plan)?;
    if let [p] = spec.filter.as_slice() {
        proof.constant(p, 0)?;
    }
    if proof.scans.len() < 2 || proof.scans.len() != proof.keys.len() || proof.seed.is_none() {
        return None;
    }
    for item in &spec.projection {
        proof.bind(&item.expression)?;
    }
    Some(proof)
}

fn comparison(
    left: InputSlot,
    right: std::sync::Arc<PhysicalExpr>,
) -> Result<std::sync::Arc<PhysicalExpr>, Unsupported> {
    PhysicalExpr::try_new(
        PhysicalExprKind::NativeCompare(
            Comparison::Eq,
            None,
            PhysicalExpr::input(left, Oid::INT4.sql_type()),
            right,
        ),
        Oid::BOOL.sql_type(),
    )
    .map_err(|_| Unsupported)
}

impl Chain {
    // A strict equality above a FULL join rejects the NULL extension on
    // its own side. Two restrictions permit an inner product only after
    // both keys have been proven equal to the same non-null integer.
    fn fixed_full(node: &LogicalPlan<'_>, spec: &ProjectionSpec<'_>) -> Option<Self> {
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Full,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return None;
        };
        if !on_probes.is_empty()
            || !spec.order.is_empty()
            || !spec.group_keys.is_empty()
            || !spec.group_sets.is_empty()
            || !spec.having.is_empty()
            || spec.distinct
        {
            return None;
        }
        let [test] = conditions.as_slice() else {
            return None;
        };
        let (a, b) = access::join_equality(test, query::RelationIndex(1))?;
        if a.relation.0 != 0 || a.column_type.sql_type.builtin() != Some(Oid::INT4) {
            return None;
        }
        let ids = vec![a.catalog_id()?.0, b];
        for (i, n) in [left, right].into_iter().enumerate() {
            if !matches!(n.as_ref(),LogicalPlan::Scan{relation,table,lock:None} if relation.0==i && table.sampling.is_none() && table.index_hints.is_none())
            {
                return None;
            }
        }
        let side = |e: &Expr| {
            let (i, id) = key(e)?;
            (*ids.get(i)? == id).then_some(i)
        };
        for p in &spec.projection {
            side(&p.expression)?;
        }
        let mut fixed = [None, None];
        for p in &spec.filter {
            let Predicate::Compare {
                operator,
                left,
                right,
                ..
            } = p
            else {
                return None;
            };
            if access::key_comparison(*operator) != Some(Comparison::Eq) {
                return None;
            }
            let (col, value) = match (left, right) {
                (col, Expr::SignedInteger { value, .. })
                | (Expr::SignedInteger { value, .. }, col) => (col, *value),
                _ => return None,
            };
            i32::try_from(value).ok()?;
            if fixed[side(col)?].replace(value).is_some() {
                return None;
            }
        }
        let (kind, value) = match fixed {
            [Some(x), Some(y)] if x == y => (JoinKind::Inner, x),
            [Some(x), None] => (JoinKind::Left, x),
            [None, Some(y)] => (JoinKind::Right, y),
            _ => return None,
        };
        Some(Self {
            ids,
            seed: 0,
            value,
            kind,
        })
    }

    pub(super) fn choose<C: PlanCatalog>(
        catalog: &C,
        plan: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Result<Option<Self>, C::Error> {
        if !catalog.index_scans_enabled() || !catalog.join_methods().nested_loop {
            return Ok(None);
        }
        if let Some(path) = Self::fixed_full(plan, spec) {
            return Ok(Some(path));
        }
        let Some(proof) = proof(plan, spec) else {
            return Ok(None);
        };
        let (seed, value) = proof.seed.ok_or(Unsupported)?;
        if seed == 1 && !catalog.join_methods().hash {
            return Ok(None);
        }
        let ids: Vec<_> = proof.keys.into_values().collect();
        for (table, id) in proof.scans.into_iter().zip(&ids).skip(seed) {
            if catalog.grouping_key(table, &[*id])?.is_none() {
                return Ok(None);
            }
        }
        Ok(Some(Self {
            ids,
            seed,
            value,
            kind: JoinKind::Left,
        }))
    }

    pub(super) fn build<C: PlanCatalog>(
        self,
        plan: LogicalPlan<'_>,
        spec: &mut ProjectionSpec<'_>,
        catalog: &mut C,
        parameters: &mut BTreeMap<usize, SqlType>,
    ) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
        let reverse = self.kind == JoinKind::Right;
        let mut pending = vec![plan];
        let mut slots = Vec::new();
        let mut origins = Vec::new();
        let mut prefix = None;
        let mut chain = None;
        let mut columns = Vec::new();
        let mut previous = InputSlot(0);
        let mut first = InputSlot(0);
        while let Some(node) = pending.pop() {
            if let LogicalPlan::Join { left, right, .. } = node {
                if reverse {
                    pending.push(*left);
                    pending.push(*right);
                } else {
                    pending.push(*right);
                    pending.push(*left);
                }
                continue;
            }
            let i = slots.len();
            let scan = input(node, &[], &slots, &[], catalog, parameters)?;
            let id = self.ids[if reverse { 1 - i } else { i }];
            let key = InputSlot(
                scan.slots
                    .iter()
                    .position(|n| *n == id)
                    .ok_or(Unsupported)?,
            );
            let width = columns.len();
            if i >= self.seed {
                scan.append_columns(&mut columns)?;
            }
            slots.push(scan.slots);
            origins.push(scan.origin);
            if i < self.seed {
                prefix = Some((outer_node(scan.source), key));
                continue;
            }
            let Inner::Table(table) = scan.source else {
                return Err(Unsupported.into());
            };
            let bound = ScalarValue::bigint(self.value);
            let root = if let Some(index) = catalog
                .covering_index(&table, &[id], &[id])?
                .filter(|p| !p.fetch_heap && p.positions == [0])
            {
                Node::Scan {
                    table,
                    access: ScanAccess::Secondary {
                        index: index.storage,
                        key: IndexSearch::Tuple(TupleSearch {
                            bound: vec![bound],
                            comparison: Comparison::Eq,
                            bitmap: false,
                            heap: Some(HeapFetch::Member {
                                position: 0,
                                covered: true,
                            }),
                        }),
                    },
                }
            } else {
                Node::Filter {
                    input: Box::new(outer_node(Inner::Table(table))),
                    predicates: vec![comparison(
                        key,
                        PhysicalExpr::constant(bound, Oid::INT4.sql_type()),
                    )?],
                }
            };
            let current = InputSlot(width + key.0);
            chain = Some(if let Some(outer) = chain {
                let layout = RowLayout::new(columns[width..].to_vec());
                for col in &mut columns[width..] {
                    col.nullable = true;
                }
                let predicates = if i == 1 {
                    Vec::new()
                } else {
                    vec![comparison(
                        previous,
                        PhysicalExpr::input(current, Oid::INT4.sql_type()),
                    )?]
                };
                Node::Join {
                    outer: Box::new(outer),
                    inner: Inner::Query(Box::new(PhysicalPlan {
                        root,
                        output: layout,
                    })),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: JoinCondition {
                        predicates,
                        output: if self.kind == JoinKind::Inner {
                            JoinOutput::Matches
                        } else {
                            JoinOutput::PreserveLeft {
                                null_width: columns.len() - width,
                            }
                        },
                        reuse: InnerReuse::Scan,
                        on_probes: vec![],
                        lateral: false,
                        left_nulls: None,
                        parent_width: 0,
                    },
                }
            } else {
                first = key;
                root
            });
            previous = current;
        }
        let mut root = chain.ok_or(Unsupported)?;
        if let Some((outer, key)) = prefix {
            let rhs = InputSlot(slots[0].len() + first.0);
            let width = columns.len();
            root = Node::Join {
                outer: Box::new(outer),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root,
                    output: RowLayout::new(columns),
                })),
                method: JoinMethod::Hash {
                    outer: vec![key],
                    inner: first,
                },
                condition: JoinCondition {
                    predicates: vec![comparison(
                        key,
                        PhysicalExpr::input(rhs, Oid::INT4.sql_type()),
                    )?],
                    output: JoinOutput::PreserveLeft { null_width: width },
                    reuse: InnerReuse::Scan,
                    on_probes: vec![],
                    lateral: false,
                    left_nulls: None,
                    parent_width: 0,
                },
            };
        }
        if reverse {
            use executor::plan::{Projection, ProjectionItem};
            let split = slots[0].len();
            let items = (split..split + slots[1].len())
                .chain(0..split)
                .map(|i| ProjectionItem::Forward(InputSlot(i)))
                .collect();
            root = Node::Projection {
                input: Box::new(root),
                expressions: Projection::Expressions {
                    items,
                    memo_slots: 0,
                },
            };
            slots.reverse();
            origins.reverse();
        }
        spec.filter.clear();
        Ok((root, slots, origins))
    }
}

/// Projection requirements that are not available inside join_tree.
#[derive(Clone, Copy)]
pub(super) enum Access {
    Record(super::record_join::Request),
    Single(super::single_row::Request),
    Derived(super::derived_probe::Request),
    Reverse(super::derived_probe::Reverse),
    Lookup,
    KeyProduct,
    KeyAlternatives,
    Frequency,
    Composite(u64),
    FixedGroup,
    ProjectedKey,
    Driver(u64),
    NestedKey { column: u64, value: i64 },
}

pub(super) fn access_path(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<Access> {
    if let Some(key) = composite_driver(spec, node) {
        return Some(Access::Composite(key));
    }
    if super::multiplicity::filtered_count(spec,node) {
        return Some(Access::Frequency);
    }
    if super::or_join::count_alternatives(spec, node) {
        return Some(Access::KeyAlternatives);
    }
    if projected_key(spec,node).is_some() {
        return Some(Access::ProjectedKey);
    }
    if spec.fixed_distinct.is_some() {
        return Some(Access::FixedGroup);
    }
    if key_product(spec, node).is_some() {
        return Some(Access::KeyProduct);
    }
    if let Some(key) = nested_key(spec, node) {
        return Some(key);
    }
    if filtered_key(spec, node) {
        return Some(Access::Lookup);
    }
    if let Some(key) = driver_key(spec, node) {
        return Some(Access::Driver(key));
    }
    if let Some(path) = super::derived_probe::Reverse::request(spec, node) {
        return Some(Access::Reverse(path));
    }
    if let Some(path) = super::derived_probe::request(spec, node) {
        return Some(Access::Derived(path));
    }
    if let Some(single) = super::single_row::request(spec, node) {
        return Some(Access::Single(single));
    }
    if let Some(record) = super::record_join::request(spec) {
        return Some(Access::Record(record));
    }
    if !spec.order.is_empty()
        || !spec.having.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || spec.filter.len() != 1
        || !spec
            .projection
            .iter()
            .all(|p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0))
    {
        return None;
    }
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        operator,
        right: Expr::SignedInteger { .. },
        ..
    } = &spec.filter[0]
    else {
        return None;
    };
    if v.relation.0 != 0
        || !v.column_type.sql_type.is_signed_integer()
        || access::key_comparison(*operator) != Some(Comparison::Eq)
    {
        return None;
    }
    let mut n = node;
    while let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = n
    {
        let LogicalPlan::Scan {
            relation,
            table,
            lock: None,
        } = right.as_ref()
        else {
            return None;
        };
        if table.index_hints.is_some() || !on_probes.is_empty() {
            return None;
        }
        let (eq, rest) = conditions.split_first()?;
        let (from, _) = access::join_equality(eq, *relation)?;
        if !from.column_type.sql_type.is_signed_integer() {
            return None;
        }
        for p in rest {
            let Predicate::Logical {
                operator: query::LogicalOperator::And,
                operands,
            } = p
            else {
                return None;
            };
            if !operands.iter().all(|e| {
                matches!(e, Expr::Boolean(_))
                    || matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0<relation.0)
            }) {
                return None;
            }
        }
        n = left;
    }
    matches!(n,LogicalPlan::Scan{table,lock:None,..} if table.index_hints.is_none())
        .then_some(Access::Lookup)
}

pub(super) fn seek<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    filter: &[Predicate],
    range: bool,
) -> Result<(), C::Error> {
    let Node::Scan {
        table,
        access: path,
    } = node
    else {
        return Ok(());
    };
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        ..
    }] = filter
    else {
        return Ok(());
    };
    let Some(id) = v.catalog_id() else {
        return Ok(());
    };
    let keys = access::search_keys(filter);
    let Some(key) = access::index_search_key(&keys, id.0, range) else {
        return Ok(());
    };
    let index = if matches!(key, IndexSearch::Point(_)) {
        catalog.strict_point_index(table, id.0)?
    } else {
        catalog.covering_index(table, &[id.0], &[id.0])?
    };
    if let Some(index) = index.filter(|p| p.positions == [0]) {
        *path = ScanAccess::Secondary {
            index: index.storage,
            key,
        };
    }
    Ok(())
}

pub(super) fn probe<C: PlanCatalog>(
    catalog: &C,
    inner: &mut super::Input<C::Table, C::Index>,
    slot: InputSlot,
    conditions: &[Predicate],
    relation: query::RelationIndex,
) -> Result<bool, C::Error> {
    let (_, key) = access::join_equality(&conditions[0], relation).ok_or(Unsupported)?;
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let Some(index) = catalog
        .strict_point_index(table, key)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(false);
    };
    super::reduce::install_cover::<C>(&mut inner.source, &inner.slots, &inner.columns, index)?;
    let Inner::Query(plan) = &mut inner.source else {
        unreachable!()
    };
    let Node::Scan {
        access: ScanAccess::Secondary { key, .. },
        ..
    } = &mut plan.root
    else {
        unreachable!()
    };
    *key = IndexSearch::Outer {
        slot,
        position: 0,
        covered: true,
    };
    Ok(true)
}

/// A single integer equality can read the bound prefix directly from
/// the index if the consumer needs only that key and literal outputs.
pub(super) fn covered_lookup<C: PlanCatalog>(
    catalog: &C,
    table: &super::ScanTable<C::Table>,
    spec: &ProjectionSpec<'_>,
) -> Result<Option<super::AccessStrategy<C::Index>>, C::Error> {
    if spec.distinct
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
    {
        return Ok(None);
    }
    let [Predicate::Compare { left, right, .. }] = spec.filter.as_slice() else {
        return Ok(None);
    };
    let col = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), Expr::SignedInteger { .. })
        | (Expr::SignedInteger { .. }, Expr::Column(ColumnRef::Column(v))) => v,
        _ => return Ok(None),
    };
    let Some(id) = col.catalog_id() else {
        return Ok(None);
    };
    if !col.column_type.sql_type.is_signed_integer()
        || !spec.projection.iter().all(|p| match &p.expression {
            Expr::Column(ColumnRef::Column(v)) => v.catalog_id() == Some(id),
            Expr::SignedInteger { .. } | Expr::Boolean(_) | Expr::Null => true,
            _ => false,
        })
    {
        return Ok(None);
    }
    let Some(IndexSearch::Point(value)) =
        access::index_search_key(&access::search_keys(&spec.filter), id.0, false)
    else {
        return Ok(None);
    };
    // A compact primary point already returns the projected key without
    // opening an index cursor. Keep it eligible for cached point reads.
    if table.origin.primary_key == Some(id.0) && !spec.set_member {
        return Ok(None);
    }
    let Some(path) = catalog
        .covering_index(&table.handle, &[id.0], &[id.0])?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(None);
    };
    let key = TupleSearch {
        heap: Some(HeapFetch::Member {
            position: 0,
            covered: true,
        }),
        bound: vec![value],
        comparison: query::Comparison::Eq,
        bitmap: false,
    };
    Ok(Some(super::AccessStrategy::Index {
        storage: path.storage,
        value: IndexSearch::Tuple(key),
    }))
}
// A left-deep chain may only need one key of its wide driving table.
// Later unconditional joins may repeat those rows but do not need more
// attributes from the driver.
fn driver_key(spec: &ProjectionSpec<'_>, mut node: &LogicalPlan<'_>) -> Option<u64> {
    if !spec.filter.is_empty()
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || spec.lock.is_some()
        || !spec
            .projection
            .iter()
            .all(|p| matches!(&p.expression,Expr::Column(ColumnRef::Column(v)) if v.relation.0>0))
    {
        return None;
    }
    let mut trailing = false;
    while let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = node
    {
        if !on_probes.is_empty() || !matches!(**right, LogicalPlan::Scan { lock: None, .. }) {
            return None;
        }
        if let LogicalPlan::Scan {
            table, lock: None, ..
        } = &**left
        {
            if !trailing || table.sampling.is_some() || table.index_hints.is_some() {
                return None;
            }
            let [eq] = conditions.as_slice() else {
                return None;
            };
            let (v, _) = access::join_equality(eq, query::RelationIndex(1))?;
            if v.relation.0 != 0 || !v.column_type.sql_type.is_signed_integer() {
                return None;
            }
            return Some(v.catalog_id()?.0);
        }
        if !matches!(
            conditions.as_slice(),
            [] | [Predicate::Truth(Expr::Boolean(true))]
        ) {
            return None;
        }
        trailing = true;
        node = left;
    }
    None
}

pub(super) fn cover_driver<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    key: u64,
) -> Result<bool, C::Error> {
    let Node::Scan { table, access } = root else {
        return Ok(false);
    };
    let Some(index) = catalog
        .covering_index(table, &[key], &[key])?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(false);
    };
    *access = super::merge_group::scan(index);
    Ok(true)
}
// An expression evaluated after null extension may read the key even
// when it cannot be used to restrict the right scan itself.
fn filtered_key(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> bool {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return false;
    };
    let [eq] = conditions.as_slice() else {
        return false;
    };
    if spec.filter.is_empty()||!on_probes.is_empty()||!spec.having.is_empty()||!spec.group_keys.is_empty()||!spec.group_sets.is_empty() || spec.lock.is_some()
        || ![left,right].iter().all(|n|matches!(n.as_ref(),LogicalPlan::Scan{table,lock:None,..} if table.sampling.is_none() && table.index_hints.is_none())){return false}
    let Some((a, key)) = access::join_equality(eq, query::RelationIndex(1)) else {
        return false;
    };
    fn safe(e: &Expr, key: u64) -> bool {
        match e {
            Expr::Column(ColumnRef::Column(v)) => {
                v.relation.0 == 0 || v.catalog_id().is_some_and(|id| id.0 == key)
            }
            Expr::Column(_) | Expr::Subquery { .. } | Expr::Window(_) | Expr::Aggregate(_) => false,
            _ => !e.any_child(|c| !safe(c, key)),
        }
    }
    a.column_type.sql_type.is_signed_integer()
        && spec
            .filter
            .iter()
            .any(|p| p.any_child(|e| matches!(e, Expr::Case(_) | Expr::Coalesce { .. })))
        && spec.filter.iter().all(|p| !p.any_child(|e| !safe(e, key)))
        && spec.projection.iter().all(|p| safe(&p.expression, key))
}

// A LEFT (B LEFT C) ON B.k = constant may restrict the preserved
// input B, but must retain every matching C and the lower ON predicate.
fn nested_key(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<Access> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    let LogicalPlan::Join {
        left: b,
        right: c,
        kind: JoinKind::Left,
        conditions: child,
        on_probes: probes,
        lock: None,
    } = &**right
    else {
        return None;
    };
    let (
        LogicalPlan::Scan { lock: None, .. },
        LogicalPlan::Scan {
            lock: None,
            relation,
            ..
        },
        LogicalPlan::Scan { lock: None, .. },
        [test],
    ) = (&**left, &**b, &**c, conditions.as_slice())
    else {
        return None;
    };
    if !on_probes.is_empty()
        || !probes.is_empty()
        || !test.is_immutable()
        || !child.iter().all(Predicate::is_immutable)
        || !spec.filter.is_empty()
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || spec.lock.is_some()
    {
        return None;
    }
    let mut proof = Proof::default();
    proof.constant(test, relation.0)?;
    let column = proof.keys[&relation.0];
    // Only use a covering path if all consumers can be supplied from
    // the key. Reject opaque references such as whole-row arguments.
    fn covered(e: &Expr, side: usize, id: u64) -> bool {
        match e {
            Expr::Column(ColumnRef::Column(v)) => {
                v.relation.0 != side || v.catalog_id().is_some_and(|c| c.0 == id)
            }
            Expr::Column(_) | Expr::OuterColumn { .. } | Expr::Subquery { .. } => false,
            _ => !e.any_child(|c| !covered(c, side, id)),
        }
    }
    if !spec
        .projection
        .iter()
        .all(|p| covered(&p.expression, relation.0, column))
        || !child.iter().all(|p| {
            let mut ok = true;
            p.for_each_child(|e| ok &= covered(e, relation.0, column));
            ok
        })
    {
        return None;
    }
    Some(Access::NestedKey {
        column,
        value: proof.seed?.1,
    })
}

pub(super) fn restrict_nested<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    column: u64,
    value: i64,
) -> Result<(), C::Error> {
    let Node::Join {
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
        ..
    } = root
    else {
        return Ok(());
    };
    if condition.predicates.len() != 1
        || condition.lateral
        || condition.left_nulls.is_some()
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
    {
        return Ok(());
    }
    let Node::Join {
        outer,
        condition: child,
        ..
    } = &mut plan.root
    else {
        return Ok(());
    };
    if !matches!(child.output, JoinOutput::PreserveLeft { .. }) || child.left_nulls.is_some() {
        return Ok(());
    }
    let Node::Scan { table, access } = &mut **outer else {
        return Ok(());
    };
    if !matches!(
        access,
        ScanAccess::Table(executor::plan::PrimaryScan::Serial(
            executor::plan::PrimaryKeySelection::Full
        ))
    ) {
        return Ok(());
    }
    let Some(path) = catalog
        .covering_index(table, &[column], &[column])?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(());
    };
    *access = ScanAccess::Secondary {
        index: path.storage,
        key: IndexSearch::Tuple(TupleSearch {
            heap: Some(HeapFetch::Member {
                position: 0,
                covered: true,
            }),
            bound: vec![ScalarValue::bigint(value)],
            comparison: Comparison::Eq,
            bitmap: false,
        }),
    };
    condition.predicates.clear();
    Ok(())
}

// A fixed key is still available as a dependent output of the group.
// Keep at least one varying key so empty input never produces a row.
pub(super) fn fixed_output(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<usize> {
    let [Predicate::Compare {
        left,
        operator,
        right: Expr::SignedInteger { .. },
        ..
    }] = spec.filter.as_slice()
    else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(v)) = left else {
        return None;
    };
    if !matches!(node,LogicalPlan::Join{kind:JoinKind::Inner,..}) || v.relation.0!=0
        || access::key_comparison(*operator)!=Some(Comparison::Eq)
        || !spec.group_keys.is_empty() || !spec.having.is_empty() || !spec.group_sets.is_empty()
        || !spec.projection.iter().all(|t|matches!(&t.expression,Expr::Column(ColumnRef::Column(c)) if c.column_type.sql_type.is_signed_integer()))
        || spec.projection.iter().all(|t|&t.expression==left){return None;}
    spec.projection.iter().position(|t| &t.expression == left)
}

// A product with an independent input can use two covering lookups
// if the first lookup supplies every output, and the trailing table
// supplies only its join key.
fn key_product(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<()> {
    let LogicalPlan::Join {
        left,
        right,
        conditions,
        kind: JoinKind::Inner,
        lock: None,
        on_probes,
    } = node
    else {
        return None;
    };
    let LogicalPlan::Join {
        left: first,
        right: middle,
        conditions: cross,
        kind: JoinKind::Inner,
        lock: None,
        on_probes: extra,
    } = &**left
    else {
        return None;
    };
    let [condition] = conditions.as_slice() else {
        return None;
    };
    let (key, _) = access::join_equality(condition, query::RelationIndex(2))?;
    let [Predicate::Compare {
        left: field,
        operator,
        right: Expr::SignedInteger { .. },
        ..
    }] = spec.filter.as_slice()
    else {
        return None;
    };
    if key.relation.0 != 1
        || !cross.is_empty()
        || !extra.is_empty()
        || !on_probes.is_empty()
        || !matches!(**first, LogicalPlan::Scan { lock: None, .. })
        || !matches!(**middle, LogicalPlan::Inline { lateral: false, .. })
        || !matches!(**right, LogicalPlan::Scan { lock: None, .. })
        || !matches!(field,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0 && v.column_type.sql_type.is_signed_integer())
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !spec.order.is_empty()
        || !spec.having.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || !spec.projection.iter().all(|t| matches!((&t.expression,field),
            (Expr::Column(ColumnRef::Column(a)),Expr::Column(ColumnRef::Column(b))) if a.identity==b.identity && a.relation==b.relation))
    {
        return None;
    }
    Some(())
}

pub(super) fn seek_covered<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    filter: &[Predicate],
) -> Result<(), C::Error> {
    let Node::Scan {
        table,
        access: path,
    } = node
    else {
        return Ok(());
    };
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(v)),
        ..
    }] = filter
    else {
        return Ok(());
    };
    let Some(id) = v.catalog_id() else {
        return Ok(());
    };
    let Some(IndexSearch::Point(value)) =
        access::index_search_key(&access::search_keys(filter), id.0, false)
    else {
        return Ok(());
    };
    if let Some(index) = catalog
        .strict_point_index(table,id.0)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    {
        *path = ScanAccess::Secondary {
            index: index.storage,
            key: IndexSearch::Tuple(TupleSearch {
                heap: Some(HeapFetch::Member {
                    position: 0,
                    covered: true,
                }),
                bound: vec![value],
                comparison: Comparison::Eq,
                bitmap: false,
            }),
        };
    }
    Ok(())
}

// Only a projected lookup key is needed from the trailing scan. The
// preceding lateral SELECT supplies one immutable row for every prefix.
fn projected_key(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<()> {
    let LogicalPlan::Join {
        left,
        right,
        conditions,
        kind: JoinKind::Left,
        lock: None,
        on_probes,
    } = node
    else {
        return None;
    };
    let LogicalPlan::Scan {
        relation,
        lock: None,
        ..
    } = &**right
    else {
        return None;
    };
    let [condition] = conditions.as_slice() else {
        return None;
    };
    let (v, key) = access::join_equality(condition, *relation)?;
    let LogicalPlan::Join {
        right: computed,
        kind: JoinKind::Left,
        conditions: join,
        lock: None,
        on_probes: extra,
        ..
    } = &**left
    else {
        return None;
    };
    let LogicalPlan::Inline {
        input,
        lateral: true,
        ..
    } = &**computed
    else {
        return None;
    };
    let LogicalPlan::Project { input, columns, .. } = &**input else {
        return None;
    };
    if !matches!(**input, LogicalPlan::OneRow)
        || !columns
            .iter()
            .all(|t| t.expression.is_immutable() && !t.expression.contains_set_returning_call())
        || !matches!(join.as_slice(), [Predicate::Truth(Expr::Boolean(true))])
        || !matches!(v.identity, query::ColumnIdentity::Output(_))
        || v.relation.0 + 1 != relation.0
        || !v.column_type.sql_type.is_signed_integer()
        || !on_probes.is_empty()
        || !extra.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec
            .filter
            .iter()
            .all(|p| access::prefix_filter(p, relation.0))
        || !spec.projection.iter().all(|t| {
            matches!(&t.expression,Expr::Column(ColumnRef::Column(c))
            if c.relation!=*relation || c.catalog_id().is_some_and(|id|id.0==key))
        })
    {
        return None;
    }
    Some(())
}

/// Prove that every optional relation is used only for the attributes
/// in its equality key. All probes read the same preserved input.
fn composite_driver(spec: &ProjectionSpec<'_>, mut node: &LogicalPlan<'_>) -> Option<u64> {
    if !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.lock.is_some()
        || spec.distinct
    {
        return None;
    }
    let [Predicate::Compare {
        left,
        right: Expr::SignedInteger { .. },
        operator,
        ..
    }] = spec.filter.as_slice()
    else {
        return None;
    };
    let (0, driver) = key(left)? else { return None };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let mut outputs = spec
        .projection
        .iter()
        .map(|p| key(&p.expression))
        .collect::<Option<Vec<_>>>()?;
    outputs.retain(|(side, _)| *side != 0);
    let mut joined = false;
    while let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = node
    {
        let LogicalPlan::Scan {
            table,
            relation,
            lock: None,
        } = &**right
        else {
            return None;
        };
        if table.sampling.is_some()
            || table.index_hints.is_some()
            || !on_probes.is_empty()
            || conditions.len() < 2
        {
            return None;
        }
        for p in conditions {
            let (var, id) = access::join_equality(p, *relation)?;
            if var.relation.0 != 0 || !var.column_type.sql_type.is_signed_integer() {
                return None;
            }
            outputs.retain(|item| *item != (relation.0, id));
        }
        joined = true;
        node = left;
    }
    (joined
        && outputs.is_empty()
        && matches!(node,LogicalPlan::Scan{table,lock:None,..}
        if table.sampling.is_none() && table.index_hints.is_none()))
    .then_some(driver)
}

pub(super) fn composite<C: PlanCatalog>(
    catalog: &C,
    inner: &mut super::Input<C::Table, C::Index>,
    slots: &[u64],
    relation: query::RelationIndex,
    tests: &[Predicate],
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let Some(keys) = tests
        .iter()
        .map(|p| {
            let (var, id) = access::join_equality(p, relation)?;
            let outer = var.catalog_id()?.0;
            Some((id, InputSlot(slots.iter().position(|v| *v == outer)?)))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(false);
    };
    let ids = keys.iter().map(|(id, _)| *id).collect::<Vec<_>>();
    let Some(path) = catalog
        .covering_index(table, &ids, &ids)?
        .filter(|p| !p.fetch_heap && p.positions.len() == ids.len())
    else {
        return Ok(false);
    };
    let slots = path.positions.iter().map(|&i| keys[i].1).collect();
    super::coalesced::indexed::<C>(
        inner,
        path.storage,
        IndexSearch::OuterTuple {
            slots,
            covered: true,
        },
    )
}
