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

//! Order a binary equijoin by its outer path, exposing the merge order
//! to a streaming aggregate. Keep both original table slot layouts.
use super::{access, Input, PlanCatalog};
use executor::plan::{
    HeapFetch, IndexSearch, Inner, JoinMethod, PhysicalNode as Node, PhysicalPlan, ScanAccess,
    SortKey, TupleSearch,
};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex};
use scalar::InputSlot;
use sql_types::{ColumnDesc, Oid, RowLayout};

pub(super) fn sort<T, I>(
    input: Node<T, I>,
    layout: RowLayout,
    slots: impl Iterator<Item = InputSlot>,
    prefix: usize,
) -> Node<T, I> {
    let keys = slots
        .map(|slot| SortKey {
            slot,
            descending: false,
            nulls_first: false,
            comparison: Default::default(),
        })
        .collect::<Vec<_>>();
    if prefix == keys.len() {
        return input;
    }
    Node::Sort {
        input: Box::new(input),
        input_layout: layout.into(),
        keys,
        presorted: prefix,
        window_order: false,
    }
}

pub(super) fn scan<I>(path: super::OrderedIndex<I>) -> ScanAccess<I> {
    ScanAccess::Secondary {
        index: path.storage,
        key: IndexSearch::Tuple(TupleSearch {
            heap: path.fetch_heap.then_some(HeapFetch::Ordered),
            bound: Vec::new(),
            comparison: Comparison::Eq,
            bitmap: false,
        }),
    }
}

pub(super) fn bind<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[u64],
    columns: &[ColumnDesc],
    inner: &mut Input<C::Table, C::Index>,
    conditions: &[Predicate],
    order: &mut Vec<(Expr, Expr)>,
) -> Result<Option<JoinMethod>, C::Error> {
    let Node::Scan {
        table: left,
        access: lhs,
    } = root
    else {
        return Ok(None);
    };
    let Inner::Table(right) = &inner.source else {
        return Ok(None);
    };
    let mut keys = Vec::new();
    let mut left_ids = Vec::new();
    let mut right_ids = Vec::new();
    let mut terms = Vec::new();
    for predicate in conditions {
        let Some((var, r)) = access::join_equality(predicate, RelationIndex(1)) else {
            return Ok(None);
        };
        let ty = &var.column_type.sql_type;
        if !ty.is_signed_integer() && ty.builtin() != Some(Oid::TEXT) {
            return Ok(None);
        }
        let Some(l) = var.catalog_id() else {
            return Ok(None);
        };
        let Some(a) = slots.iter().position(|v| *v == l.0) else {
            return Ok(None);
        };
        let Some(b) = inner.slots.iter().position(|v| *v == r) else {
            return Ok(None);
        };
        left_ids.push(l.0);
        right_ids.push(r);
        keys.push((InputSlot(a), InputSlot(b)));
        let lhs = Expr::Column(ColumnRef::Column(var));
        let Predicate::Compare { left, right, .. } = predicate else {
            return Ok(None);
        };
        let rhs = if left == &lhs { right } else { left };
        terms.push((lhs, rhs.clone()));
    }
    let mut prefix = 0;
    if catalog.index_scans_enabled() {
        if let Some(path) = catalog.distinct_index(left, &left_ids, slots)? {
            prefix = path.positions.len();
            let mut permutation = (0..keys.len()).collect::<Vec<_>>();
            permutation.sort_by_key(|i| {
                path.positions
                    .iter()
                    .position(|p| p == i)
                    .unwrap_or(usize::MAX)
            });
            keys = permutation.iter().map(|&i| keys[i]).collect();
            terms = permutation.iter().map(|&i| terms[i].clone()).collect();
            right_ids = permutation.iter().map(|&i| right_ids[i]).collect();
            *lhs = scan(path);
        }
    }
    let path = if catalog.index_scans_enabled() {
        catalog.distinct_index(right, &right_ids, &inner.slots)?
    } else {
        None
    };
    let mut desc = Vec::new();
    inner.append_columns(&mut desc)?;
    let plan = PhysicalPlan {
        root: Node::OneRow,
        output: RowLayout::new(desc),
    };
    let mut child = super::outer_node(std::mem::replace(
        &mut inner.source,
        Inner::Query(Box::new(plan)),
    ));
    // The materialized inner must support replaying an entire matching
    // run. Sort it in full unless the access path supplies every key.
    let mut supplied = 0;
    if let (Some(path), Node::Scan { access, .. }) = (path, &mut child) {
        if path.positions.iter().copied().eq(0..keys.len()) {
            supplied = keys.len();
        }
        *access = scan(path);
    }
    let Inner::Query(plan) = &mut inner.source else {
        unreachable!()
    };
    plan.root = sort(
        child,
        plan.output.clone(),
        keys.iter().map(|p| p.1),
        supplied,
    );
    *root = sort(
        std::mem::replace(root, Node::OneRow),
        RowLayout::new(columns.to_vec()),
        keys.iter().map(|p| p.0),
        prefix,
    );
    *order = terms;
    Ok(Some(JoinMethod::Merge { keys }))
}

/// A DISTINCT ON input keeps its key order while a ProjectSet repeats
/// each key. Merge on that order if it also satisfies the final ORDER BY.
pub(super) fn ordered_sets<T, I>(
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    spec: &mut super::ProjectionSpec<'_>,
) -> Option<()> {
    let [order] = spec.order.as_slice() else {
        return None;
    };
    if order.descending
        || order.nulls_first
        || order.comparison != sql_types::query::SortComparison::Default
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.input_order.is_empty()
        || spec
            .projection
            .iter()
            .any(|p| p.expression.contains_window() || p.expression.contains_aggregate())
    {
        return None;
    }
    let expr = match &order.expression {
        Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
        e => e,
    };
    let Expr::Column(ColumnRef::Column(key)) = expr else {
        return None;
    };
    let Node::Join {
        method,
        condition,
        inner: Inner::Query(plan),
        ..
    } = root
    else {
        return None;
    };
    let JoinMethod::Hash { outer, inner } = method else {
        return None;
    };
    let [left] = outer.as_slice() else {
        return None;
    };
    if condition.left_nulls.is_some()
        || !matches!(
            condition.output,
            executor::plan::JoinOutput::PreserveLeft { .. }
        )
        || condition.lateral
        || condition.predicates.len() != 1
        || !condition.on_probes.is_empty()
        || key.relation.0 != 0
        || *slots.first()?.get(left.0)? != key.catalog_id()?.0
    {
        return None;
    }
    let Node::ProjectSet { input, targets } = &plan.root else {
        return None;
    };
    let Node::Distinct { keys, .. } = &**input else {
        return None;
    };
    let first = keys.first()?;
    if first.descending || first.nulls_first || targets.get(inner.0)?.input_slot()? != first.slot {
        return None;
    }
    *method = JoinMethod::Merge {
        keys: vec![(*left, *inner)],
    };
    spec.input_order.push(0);
    Some(())
}

/// A partial index can supply a merge key only when its own input
/// restrictions imply the predicate. Keep all ON clauses for recheck.
pub(super) fn partial<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[u64],
    inner: &mut Input<C::Table, C::Index>,
    conditions: &[Predicate],
    filters: &mut Vec<Predicate>,
) -> Result<Option<JoinMethod>, C::Error> {
    let (
        Node::Scan {
            table: left,
            access: lhs,
        },
        Inner::Table(right),
    ) = (&mut *root, &inner.source)
    else {
        return Ok(None);
    };
    let mut local = [Vec::new(), Vec::new()];
    for mut p in filters.iter().cloned() {
        let mut side = None;
        let mut valid = p.is_immutable();
        p.substitute_columns(&mut |mut v, level| {
            valid &= level == 0 && v.relation.0 < 2 && side.is_none_or(|s| s == v.relation.0);
            side = Some(v.relation.0);
            v.relation = RelationIndex(0);
            Some(Expr::Column(ColumnRef::Column(v)))
        });
        let Some(i) = side.filter(|_| valid) else {
            return Ok(None);
        };
        local[i].push(p);
    }
    if local.iter().any(Vec::is_empty) {
        return Ok(None);
    }
    for p in conditions {
        let Some((var, b)) = access::join_equality(p, RelationIndex(1)) else {
            continue;
        };
        let Some(a) = var.catalog_id() else { continue };
        if var.relation.0 != 0 || var.column_type.sql_type.builtin() != Some(Oid::INT4) {
            continue;
        }
        let (Some(l), Some(r)) = (
            slots.iter().position(|id| *id == a.0),
            inner.slots.iter().position(|id| *id == b),
        ) else {
            continue;
        };
        let Some((i, key)) = catalog.partial_join_index(left, a.0, &local[0])? else {
            continue;
        };
        let Some((j, other)) = catalog.partial_join_index(right, b, &local[1])? else {
            continue;
        };
        let mut fields = Vec::new();
        inner.append_columns(&mut fields)?;
        let plan = PhysicalPlan {
            root: Node::OneRow,
            output: RowLayout::new(fields),
        };
        let source = std::mem::replace(&mut inner.source, Inner::Query(Box::new(plan)));
        let (Inner::Table(table), Inner::Query(plan)) = (source, &mut inner.source) else {
            unreachable!()
        };
        plan.root = Node::Scan {
            table,
            access: ScanAccess::Secondary {
                index: j,
                key: other,
            },
        };
        *lhs = ScanAccess::Secondary { index: i, key };
        filters.clear();
        return Ok(Some(JoinMethod::Merge {
            keys: vec![(InputSlot(l), InputSlot(r))],
        }));
    }
    Ok(None)
}
