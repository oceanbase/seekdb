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

//! Bind the selected aligned leaf pairs and build their shared output layout.
use super::*;
use optimizer::{
    Unsupported,
    physical_planner::join::fractional::{Choice, PartitionJoin},
};
use physical_plan::{HeapFetch, IndexSearch, ScanAccess, SortKey, TupleSearch};

pub(in super::super) fn bind<C: PlanCatalog>(
    catalog: &C,
    plan: PartitionJoin,
    [left_parent, right_parent]: [&C::Table; 2],
    [l, r]: [&[u64]; 2],
    columns: &[ColumnDesc],
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let [a, b] = plan.keys;
    let x = l
        .iter()
        .position(|id| *id == a)
        .ok_or(crate::lower::InvalidPlan::UnboundColumn)?;
    let y = r
        .iter()
        .position(|id| *id == b)
        .ok_or(crate::lower::InvalidPlan::UnboundColumn)?;
    if plan.leaves.is_empty() || l.len() + r.len() != columns.len() {
        return Err(Unsupported.into());
    }
    let choice = plan.choice;
    let output = if plan.kind == JoinKind::Left {
        JoinOutput::PreserveLeft {
            null_width: r.len(),
        }
    } else {
        JoinOutput::Matches
    };
    let mut children = Vec::new();
    let rhs = &columns[l.len()..];
    let key = InputSlot(x);
    for partition in plan.leaves {
        let left = catalog.bind_leaf(left_parent, partition.position)?;
        let right = catalog.bind_leaf(right_parent, partition.position)?;
        catalog.observe_leaf(left_parent, &left);
        catalog.observe_leaf(right_parent, &right);
        let reuse = partition.reuse;
        let seq = |table| outer_node(Inner::Table(table));
        let (outer, inner, reuse, predicates) = match choice {
            Choice::Hash => {
                children.push(computed::chain::hash(
                    seq(left),
                    seq(right),
                    rhs.to_vec(),
                    l.len(),
                    (key, InputSlot(y)),
                    false,
                    plan.kind,
                ));
                continue;
            }
            Choice::Materialize => (
                seq(left),
                seq(right),
                InnerReuse::Materialize,
                vec![PhysicalExprBuilder::join(vec![l, r]).predicate(&plan.predicate)?],
            ),
            Choice::Lookup => {
                let Some((first, index)) = partition.indexes else {
                    return Err(Unsupported.into());
                };
                let index = catalog.bind_index(&right, index)?;
                let outer = if let Some(index) = first {
                    let index = catalog.bind_index(&left, index)?;
                    let backward = plan.order.as_ref().is_some_and(|k| k.descending);
                    Node::Scan {
                        table: left,
                        access: ScanAccess::Secondary {
                            index,
                            key: IndexSearch::Tuple(TupleSearch {
                                bound: vec![],
                                comparison: sql_types::postgres::Comparison::Eq,
                                bitmap: false,
                                heap: Some(if backward {
                                    HeapFetch::CoveredBackward
                                } else {
                                    HeapFetch::CoveredPrefix
                                }),
                            }),
                        },
                    }
                } else {
                    seq(left)
                };
                let inner = Node::Scan {
                    table: right,
                    access: ScanAccess::Secondary {
                        index,
                        key: IndexSearch::OuterTuple {
                            slots: vec![key],
                            covered: plan.order.is_some(),
                        },
                    },
                };
                let policy = if reuse {
                    InnerReuse::Memoize {
                        slot: key,
                        column: a,
                    }
                } else {
                    InnerReuse::Scan
                };
                (outer, inner, policy, vec![])
            }
        };
        children.push(Node::Join {
            outer: Box::new(outer),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: inner,
                output: RowLayout::new(rhs.to_vec()),
            })),
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                output,
                left_nulls: None,
                reuse,
                predicates: physical_expr::ExpressionGroup::predicates(predicates),
                lateral: choice == Choice::Lookup,
                parent_width: 0,
                on_probes: vec![],
            },
        });
    }
    Ok(if let Some(order) = plan.order {
        let sort = SortKey {
            slot: key,
            comparison: order.comparison,
            descending: order.descending,
            nulls_first: order.nulls_first,
        };
        merge(children, sort, &RowLayout::new(columns.to_vec()).into())
    } else {
        Node::Append { children }
    })
}
