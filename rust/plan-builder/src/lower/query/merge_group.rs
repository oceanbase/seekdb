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
use super::{Input, PlanCatalog};
use optimizer::physical_planner::join::projection::group::{Bound, Partial, Runs};
use physical_expr::InputSlot;
use physical_plan::{
    HeapFetch, IndexSearch, Inner, JoinMethod, Operator as Node, PhysicalPlan, ScanAccess, SortKey,
    TupleSearch,
};
use query::{Comparison, Predicate};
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

pub(super) fn limit_driver<C: PlanCatalog>(
    catalog: &C,
    root: Node<C::Table, C::Index>,
    prefix: optimizer::physical_planner::join::projection::Prefix,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let Node::Scan {
        table,
        access: ScanAccess::Table(physical_plan::PrimaryScan::Serial(physical_plan::PrimaryKeySelection::Full)),
    } = root else {
        return Err(optimizer::Unsupported.into());
    };
    let access = scan(super::OrderedIndex {
        storage: catalog.bind_index(&table, prefix.index)?,
        positions: vec![0],
        fetch_heap: false,
    });
    Ok(Node::Limit {
        input: Box::new(Node::Scan { table, access }),
        count: prefix.count,
        offset: 0,
    })
}

pub(super) fn bind<C: PlanCatalog>(
    plan: &optimizer::physical_planner::aggregate::GroupMerge,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[u64],
    columns: &[ColumnDesc],
    inner: &mut Input<C::Table, C::Index>,
) -> Result<JoinMethod, C::Error> {
    use super::Unsupported;
    let Node::Scan {
        table: left,
        access: lhs,
    } = root
    else {
        return Err(Unsupported.into());
    };
    let Inner::Table(right) = &inner.source else {
        return Err(Unsupported.into());
    };
    let mut keys = Vec::with_capacity(plan.keys.len());
    for (left_id, right_id) in &plan.keys {
        let a = slots
            .iter()
            .position(|id| id == left_id)
            .ok_or(Unsupported)?;
        let b = inner
            .slots
            .iter()
            .position(|id| id == right_id)
            .ok_or(Unsupported)?;
        keys.push((InputSlot(a), InputSlot(b)));
    }
    let mut prefix = 0;
    if let Some(index) = &plan.left {
        prefix = index.positions.len();
        *lhs = scan(super::OrderedIndex {
            storage: catalog.bind_index(left, index.index)?,
            positions: Vec::new(),
            fetch_heap: index.fetch_heap,
        });
    }
    let supplied = plan.right_prefix;
    let access = if let Some(index) = &plan.right {
        Some(scan(super::OrderedIndex {
            storage: catalog.bind_index(right, index.index)?,
            positions: Vec::new(),
            fetch_heap: index.fetch_heap,
        }))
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
    if let Some(chosen) = access {
        let Node::Scan { access, .. } = &mut child else {
            return Err(Unsupported.into());
        };
        *access = chosen;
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
    Ok(JoinMethod::Merge { keys })
}

/// A DISTINCT ON input keeps its key order while a ProjectSet repeats
/// each key. Merge on that order if it also satisfies the final ORDER BY.
pub(super) fn ordered_sets<T, I>(
    column: u64,
    root: &mut Node<T, I>,
    slots: &[Vec<u64>],
    spec: &mut super::ProjectionSpec<'_>,
) -> Option<()> {
    if !spec.input_order.is_empty() {
        return None;
    }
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
            physical_plan::JoinOutput::PreserveLeft { .. }
        )
        || condition.lateral
        || condition.predicates.len() != 1
        || !condition.on_probes.is_empty()
        || *slots.first()?.get(left.0)? != column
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
fn search(key: Bound) -> Result<IndexSearch, optimizer::Unsupported> {
    use values::ScalarValue;
    let (comparison, bound) = match key {
        Bound::All => (Comparison::Eq, vec![]),
        Bound::Tuple(op, value) => (op, vec![ScalarValue::bigint(value)]),
        Bound::Signed(op, value) => {
            return Ok(match op {
                Comparison::Eq => IndexSearch::Point(ScalarValue::bigint(value)),
                Comparison::Ge => IndexSearch::SignedRange {
                    lower: value,
                    upper: i64::MAX,
                },
                Comparison::Le => IndexSearch::SignedRange {
                    lower: i64::MIN,
                    upper: value,
                },
                _ => return Err(optimizer::Unsupported),
            });
        }
    };
    Ok(IndexSearch::Tuple(TupleSearch {
        bound,
        heap: Some(HeapFetch::Ordered),
        comparison,
        bitmap: false,
    }))
}

pub(super) fn partial<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[u64],
    inner: &mut Input<C::Table, C::Index>,
    choice: Partial,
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
    let [a, b] = choice.columns;
    let l = slots
        .iter()
        .position(|id| *id == a)
        .ok_or(optimizer::Unsupported)?;
    let r = inner
        .slots
        .iter()
        .position(|id| *id == b)
        .ok_or(optimizer::Unsupported)?;
    let [(i, key), (j, other)] = choice.indexes;
    let i = catalog.bind_index(left, i)?;
    let j = catalog.bind_index(right, j)?;
    let key = search(key)?;
    let other = search(other)?;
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
    Ok(Some(JoinMethod::Merge {
        keys: vec![(InputSlot(l), InputSlot(r))],
    }))
}

/// For a row count grouped entirely on the left, a matching key on
/// the right contributes its multiplicity to every left tuple. Transfer
/// that state across the join instead of expanding every matching pair.
pub(super) fn count_runs<C: PlanCatalog>(
    choice: Runs,
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
) -> Result<(), C::Error> {
    use physical_plan::{AggregateExpr as Agg, JoinOutput, Projection, ProjectionItem};
    let Node::Aggregate {
        hashed: false,
        keys,
        input,
        input_layout,
        expressions,
        sets,
    } = root
    else {
        return Ok(());
    };
    let Some((Agg::Call(count), groups)) = expressions.split_last_mut() else {
        return Ok(());
    };
    if !sets.is_empty()
        || keys.len() < 2
        || groups.len() != keys.len()
        || groups
            .iter()
            .enumerate()
            .any(|(i, g)| !matches!(g,Agg::GroupKey(s) if s.0==i))
        || !keys[0].descending
        || !keys[0].nulls_first
        || keys[0].slot.0 != 0
        || keys[0].comparison != Default::default()
    {
        return Ok(());
    }
    let Node::Sort {
        input,
        keys: order,
        input_layout: sort_layout,
        presorted: prefix,
        ..
    } = &mut **input
    else {
        return Ok(());
    };
    if order.len() != keys.len()
        || !order[0].descending
        || !order[0].nulls_first
        || order[0].slot.0 != 0
        || order[0].comparison != Default::default()
    {
        return Ok(());
    }
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    } = &mut **input
    else {
        return Ok(());
    };
    let Node::Join {
        outer,
        inner: Inner::Query(rhs),
        condition,
        method,
    } = &mut **input
    else {
        return Ok(());
    };
    let JoinMethod::Merge { keys: pairs } = method else {
        return Ok(());
    };
    let ([(a, b)], [left, right]) = (pairs.as_slice(), slots) else {
        return Ok(());
    };
    let (a, b) = (*a, *b);
    if !matches!(condition.output, JoinOutput::Matches)
        || condition.lateral
        || condition.parent_width != 0
        || !condition.on_probes.is_empty()
        || condition.left_nulls.is_some()
        || condition.predicates.len() > 1
        || items.len() != keys.len()
        || !matches!(items.first(),Some(ProjectionItem::Forward(s)) if *s==a)
        || items
            .iter()
            .any(|item| !matches!(item,ProjectionItem::Forward(s) if s.0<left.len()))
    {
        return Ok(());
    }
    let Node::Sort {
        input: driver,
        keys: driver_order,
        input_layout: driver_layout,
        ..
    } = &mut **outer
    else {
        return Ok(());
    };
    let Node::Sort {
        input: lookup,
        keys: probe_order,
        ..
    } = &mut rhs.root
    else {
        return Ok(());
    };
    let Node::Scan { table, access } = &mut **lookup else {
        return Ok(());
    };
    if !matches!(**driver, Node::Scan { .. })
        || !matches!(driver_order.as_slice(),[k] if k.slot==a)
        || !matches!(probe_order.as_slice(),[k] if k.slot==b)
    {
        return Ok(());
    }
    let (Some(id), Some(col)) = (right.get(b.0), rhs.output.column(b.0)) else {
        return Ok(());
    };
    if !col.sql_type.is_signed_integer() {
        return Ok(());
    }
    if *id != choice.column {
        return Ok(());
    }
    let index = catalog.bind_index(table, choice.index)?;
    let Some((partial, combine)) = count.row_count_calls(InputSlot(items.len())) else {
        return Ok(());
    };
    let Some(predicates) = condition
        .predicates
        .iter()
        .map(|p| {
            super::lateral_join::remap(p, &|s| {
                if s < left.len() {
                    Some(2 + s)
                } else {
                    (s == left.len() + b.0).then_some(0)
                }
            })
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(());
    };

    // The new merge input emits (key, count state). Shift the original
    // driver slots past these two fields and carry the state through sort.
    *access = ScanAccess::Secondary {
        index,
        key: IndexSearch::Tuple(TupleSearch {
            heap: Some(HeapFetch::CoveredBackward),
            bound: vec![],
            comparison: Comparison::Eq,
            bitmap: false,
        }),
    };
    let key = SortKey { slot: b, ..keys[0] };
    driver_order[0] = SortKey { slot: a, ..key };
    let local = Node::Aggregate {
        input: std::mem::replace(lookup, Box::new(Node::OneRow)),
        input_layout: rhs.output.clone().into(),
        hashed: false,
        keys: vec![key],
        sets: vec![],
        expressions: vec![Agg::GroupKey(b), Agg::Call(partial)],
    };
    rhs.output = (**driver_layout).clone();
    rhs.root = std::mem::replace(&mut **outer, local);
    *method = JoinMethod::MergeDescending {
        keys: vec![(InputSlot(0), a)],
    };
    condition.predicates = physical_expr::ExpressionGroup::predicates(predicates);
    for item in items.iter_mut() {
        if let ProjectionItem::Forward(s) = item {
            s.0 += 2;
        }
    }
    items.push(ProjectionItem::Forward(InputSlot(1)));
    let mut columns = input_layout.columns().to_vec();
    columns.push(ColumnDesc::new(Oid::BYTEA.sql_type(), false));
    *input_layout = RowLayout::new(columns).into();
    *sort_layout = input_layout.clone();
    *prefix = 1;
    *count = combine;
    Ok(())
}
