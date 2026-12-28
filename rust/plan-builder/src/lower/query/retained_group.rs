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
use super::{OrderedIndex, PlanCatalog, merge_group};
use optimizer::physical_planner::join::extension::Retained;
use physical_expr::InputSlot;
use physical_plan::{
    AggregateExpr, Inner, JoinMethod, Operator as Node, PhysicalPlan, Projection, ProjectionItem,
};

// A constant projection over independent empty grouping sets emits one
// row per set, even on an empty relation. The internal count is unused.
pub(super) fn replace_empty<T, I>(plan: &mut PhysicalPlan<T, I>) -> bool {
    let Node::Projection {
        input,
        expressions: expr @ Projection::Expressions { items, .. },
    } = &plan.root
    else {
        return false;
    };
    if !items
        .iter()
        .all(|i| matches!(i, ProjectionItem::Constant(_)))
    {
        return false;
    }
    let Node::Aggregate {
        input,
        sets,
        expressions,
        keys,
        ..
    } = &**input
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
    let Node::Projection {
        input,
        expressions: Projection::Prefix(0),
    } = &**input
    else {
        return false;
    };
    // Do not discard modifying CTEs, locking scans, or an unrecognized
    // producer. Ordinary reads cannot affect the one result per set.
    fn read_only<T, I>(node: &Node<T, I>) -> bool {
        match node {
            Node::Scan { .. } | Node::OneRow => true,
            Node::Filter { input, .. } | Node::Projection { input, .. } => read_only(input),
            Node::Join {
                outer,
                inner,
                condition,
                ..
            } if condition.on_probes.is_empty() && !condition.lateral => {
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
        plan.root = Node::Projection {
            input: Box::new(Node::OneRow),
            expressions: expr.clone(),
        };
        return true;
    }
    let children = (0..sets.len())
        .map(|_| Node::Projection {
            input: Box::new(Node::OneRow),
            expressions: expr.clone(),
        })
        .collect();
    plan.root = Node::Append { children };
    true
}

pub(super) fn bind<C: PlanCatalog>(
    catalog: &C,
    inner: &mut Inner<C::Table, C::Index>,
    choice: Retained,
    (outer, key): (InputSlot, InputSlot),
) -> Result<Option<JoinMethod>, C::Error> {
    let Inner::Query(plan) = inner else {
        return Ok(None);
    };
    let hash = || {
        matches!(choice, Retained::Hash).then(|| JoinMethod::Hash {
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
        Node::Aggregate { sets, .. } if !sets.is_empty() => Ok(hash()),
        Node::Distinct { keys, .. }
            if matches!(choice, Retained::Distinct)
                && keys
                    .first()
                    .is_some_and(|k| k.slot == key && !k.descending && !k.nulls_first) =>
        {
            Ok(merge())
        }
        Node::Aggregate {
            hashed,
            keys,
            input,
            expressions,
            sets,
            ..
        } if sets.is_empty()
            && *hashed
            && keys.len() == 1
            && matches!(expressions.get(key.0),Some(AggregateExpr::GroupKey(slot)) if *slot==keys[0].slot)
            && expressions
                .iter()
                .all(|e| matches!(e, AggregateExpr::GroupKey(_) | AggregateExpr::Dependent(_))) =>
        {
            let Retained::Group {
                output,
                index,
                fetch_heap,
            } = choice
            else {
                return Ok(None);
            };
            if key.0 != output {
                return Err(optimizer::Unsupported.into());
            }
            let Node::Projection { input, .. } = &mut **input else {
                return Ok(None);
            };
            if super::shape::full_scan(input).is_none() {
                return Ok(None);
            }
            let Node::Scan { table, access } = &mut **input else {
                return Ok(None);
            };
            // The index supplies both the streaming group order and
            // the merge order. Fetch dependent values from the heap.
            let storage = catalog.bind_index(table, index)?;
            *access = merge_group::scan(OrderedIndex {
                storage,
                positions: vec![0],
                fetch_heap,
            });
            *hashed = false;
            Ok(merge())
        }
        _ => Ok(None),
    }
}
