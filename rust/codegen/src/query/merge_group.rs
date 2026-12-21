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

fn sort<T, I>(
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
