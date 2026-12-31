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

//! Select a join path when the join equality covers only part of a
//! derived GROUP BY or DISTINCT key. Each distinct tuple must survive.
use physical_plan::OperatorKind;
use super::{merge_group, LogicalPlan, PlanCatalog};
use physical_plan::{
    AggregateExpr, Inner, JoinMethod, Operator as Node, PhysicalPlan, Projection, ProjectionItem,
};
use query::{ColumnRef, Expr};
use physical_expr::InputSlot;

pub(super) fn direct_columns(right: &LogicalPlan<'_>) -> Option<Vec<u64>> {
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = right
    else {
        return None;
    };
    let LogicalPlan::Aggregate { input, columns, .. } = &**input else {
        return None;
    };
    if !matches!(**input, LogicalPlan::Scan { .. }) {
        return None;
    }
    columns
        .iter()
        .map(|p| {
            let Expr::Column(ColumnRef::Column(v)) = &p.expression else {
                return None;
            };
            Some(v.catalog_id()?.0)
        })
        .collect()
}

// A constant projection over independent empty grouping sets emits one
// row per set, even on an empty relation. The internal count is unused.
pub(super) fn replace_empty<T, I>(plan: &mut PhysicalPlan<T, I>) -> bool {
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: expr @ Projection::Expressions { items, .. },
    }, .. } = &plan.root
    else {
        return false;
    };
    if !items
        .iter()
        .all(|i| matches!(i, ProjectionItem::Constant(..)))
    {
        return false;
    }
    let Node { kind: OperatorKind::Aggregate {
        input,
        sets,
        expressions,
        keys,
        ..
    }, .. } = &**input
    else {
        return false;
    };
    if !keys.is_empty()
        || sets.is_empty()
        || !sets.iter().all(|s| s.key_count == 0 && s.order.is_empty())
        || !matches!(expressions.as_slice(), [AggregateExpr::CountAll])
    {
        return false;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions: Projection::Prefix(0),
    }, .. } = &**input
    else {
        return false;
    };
    // Do not discard modifying CTEs, locking scans, or an unrecognized
    // producer. Ordinary reads cannot affect the one result per set.
    fn read_only<T, I>(node: &Node<T, I>) -> bool {
        match node {
            Node { kind: OperatorKind::Scan { .. }, .. } | Node { kind: OperatorKind::OneRow, .. } => true,
            Node { kind: OperatorKind::Filter { input, .. }, .. } | Node { kind: OperatorKind::Projection { input, .. }, .. } => read_only(input),
            Node { kind: OperatorKind::Join {
                outer,
                inner,
                condition,
                ..
            }, .. } if condition.on_probes.is_empty() && !condition.lateral => {
                read_only(outer)
                    && match inner {
                        Inner::Table(_) => true,
                        Inner::Query(plan) => read_only(&plan.root),
                    }
            }
            _ => false,
        }
    }
    if !read_only(input) {
        return false;
    }
    if sets.len() == 1 {
        plan.root = Node::draft(OperatorKind::Projection {
            input: Box::new(Node::draft(OperatorKind::OneRow)),
            expressions: expr.clone(),
        });
        return true;
    }
    let children = (0..sets.len())
        .map(|_| Node::draft(OperatorKind::Projection {
            input: Box::new(Node::draft(OperatorKind::OneRow)),
            expressions: expr.clone(),
        }))
        .collect();
    plan.root = Node::draft(OperatorKind::Append { children });
    true
}

pub(super) fn choose<C: PlanCatalog>(
    catalog: &C,
    inner: &mut Inner<C::Table, C::Index>,
    columns: Option<&[u64]>,
    (outer, key): (InputSlot, InputSlot),
) -> Result<Option<JoinMethod>, C::Error> {
    let Inner::Query(plan) = inner else {
        return Ok(None);
    };
    let methods = catalog.join_methods();
    let hash = || {
        methods.hash.then(|| JoinMethod::Hash {
            outer: vec![outer],
            inner: key,
        })
    };
    let merge = || {
        Some(JoinMethod::MergeFromRight {
            keys: vec![(outer, key)],
        })
    };
    if replace_empty(plan) {
        return Ok(hash());
    }
    match &mut plan.root {
        Node { kind: OperatorKind::Aggregate { sets, .. }, .. } if !sets.is_empty() => Ok(hash()),
        Node { kind: OperatorKind::Distinct { keys, .. }, .. }
            if methods.merge
                && catalog.sort_enabled()
                && keys
                    .first()
                    .is_some_and(|k| k.slot == key && !k.descending && !k.nulls_first) =>
        {
            Ok(merge())
        }
        Node { kind: OperatorKind::Aggregate {
            hashed,
            keys,
            input,
            expressions,
            sets,
            ..
        }, .. } if methods.merge
            && catalog.sort_enabled()
            && catalog.index_scans_enabled()
            && sets.is_empty()
            && *hashed
            && keys.len() == 1
            && matches!(expressions.get(key.0),Some(AggregateExpr::GroupKey(slot)) if *slot==keys[0].slot)
            && expressions
                .iter()
                .all(|e| matches!(e, AggregateExpr::GroupKey(_) | AggregateExpr::Dependent(_))) =>
        {
            let Some(columns) = columns else {
                return Ok(None);
            };
            let Some(&id) = columns.get(key.0) else {
                return Ok(None);
            };
            let Node { kind: OperatorKind::Projection { input, .. }, .. } = &mut **input else {
                return Ok(None);
            };
            if super::shape::full_scan(input).is_none() {
                return Ok(None);
            }
            let Node { kind: OperatorKind::Scan { table, access }, .. } = &mut **input else {
                return Ok(None);
            };
            // The index supplies both the streaming group order and
            // the merge order. Fetch dependent values from the heap.
            if let Some(mut path) = catalog
                .covering_index(table, &[id], &[id])?
                .filter(|p| p.positions == [0])
            {
                path.fetch_heap |= columns.iter().any(|&c| c != id);
                *access = merge_group::scan(path);
                *hashed = false;
                return Ok(merge());
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}
