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

//! Stream a many-row outer-join tree into a right semi join. Store only
//! the preserved candidates and emit each of their rows at most once.
//! Each input keeps the columns read by its join keys or the final filter.
use super::*;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    Projection, ProjectionItem,
};
use sql_types::{ColumnDesc, RowLayout, SqlType};
use std::collections::BTreeMap;

use optimizer::physical_planner::subquery::BranchPlan;

struct Branch<T, I> {
    plan: PhysicalPlan<T, I>,
}

fn condition<T, I>(output: JoinOutput) -> JoinCondition<T, I> {
    JoinCondition {
        output,
        predicates: Default::default(),
        on_probes: vec![],
        reuse: InnerReuse::Scan,
        lateral: false,
        parent_width: 0,
        left_nulls: None,
    }
}

fn branch<C: PlanCatalog>(
    path: &BranchPlan,
    node: LogicalOperator<'_>,
    catalog: &mut C,
    params: &mut BTreeMap<usize, SqlType>,
    start: &mut usize,
) -> Result<Branch<C::Table, C::Index>, C::Error> {
    let begin = *start;
    if let LogicalOperator::Join {
        left,
        right,
        conditions,
        ..
    } = node
    {
        let left = branch(path, *left, catalog, params, start)?;
        let right = branch(path, *right, catalog, params, start)?;
        let mut bindings = PhysicalExprBuilder::join(
            path.fields[..*start]
                .iter()
                .enumerate()
                .map(|(i, s)| if i < begin { &[][..] } else { s.as_slice() })
                .collect(),
        );
        let width = left.plan.output.len();
        let (a, b) = reduce::subtree_key(&conditions, width, &mut bindings).ok_or(Unsupported)?;
        let mut guard = condition(JoinOutput::PreserveLeft {
            null_width: right.plan.output.len(),
        });
        guard
            .predicates
            .push_predicate(bindings.predicate(&conditions[0])?);
        let ordered = path.merge && begin == 0 && *start == 2;
        if ordered && (a.0 != 0 || b.0 != 0) {
            return Err(Unsupported.into());
        }
        let method = if ordered {
            guard.reuse = InnerReuse::Materialize;
            JoinMethod::Merge { keys: vec![(a, b)] }
        } else {
            JoinMethod::Hash {
                outer: vec![a],
                inner: b,
            }
        };
        let mut columns = left.plan.output.columns().to_vec();
        columns.extend(right.plan.output.columns().iter().cloned().map(|mut c| {
            c.nullable = true;
            c
        }));
        let root = Node::Join {
            outer: Box::new(left.plan.root),
            inner: Inner::Query(Box::new(right.plan)),
            condition: guard,
            method,
        };
        return Ok(Branch {
            plan: PhysicalPlan {
                root,
                output: RowLayout::new(columns),
            },
        });
    }
    let scan = input(node, &[], &[], &[], catalog, params)?;
    let Inner::Table(table) = scan.source else {
        return Err(Unsupported.into());
    };
    let fields = &path.fields[begin];
    *start += 1;
    let mut columns = Vec::new();
    let mut items = Vec::new();
    for &id in fields {
        let slot = scan
            .slots
            .iter()
            .position(|&key| key == id)
            .ok_or(Unsupported)?;
        items.push(ProjectionItem::Forward(InputSlot(slot)));
        columns.push(
            scan.columns
                .iter()
                .find(|c| c.id == id)
                .ok_or(Unsupported)?
                .column_type
                .clone(),
        );
    }
    let source = match path.indexes.get(begin).ok_or(Unsupported)? {
        Some(index) => {
            let storage = catalog.bind_index(&table, *index)?;
            Node::Scan {
                table,
                access: merge_group::scan(super::OrderedIndex {
                    storage,
                    positions: vec![0],
                    fetch_heap: false,
                }),
            }
        }
        None => outer_node(Inner::Table(table)),
    };
    let root = Node::Projection {
        input: Box::new(source),
        expressions: Projection::from_items(items, 0),
    };
    Ok(Branch {
        plan: PhysicalPlan {
            root,
            output: RowLayout::new(columns),
        },
    })
}

pub(super) fn build<C: PlanCatalog>(
    path: BranchPlan,
    node: LogicalOperator<'_>,
    catalog: &mut C,
    params: &mut BTreeMap<usize, SqlType>,
) -> Result<Input<C::Table, C::Index>, C::Error> {
    let LogicalOperator::Inline { input, .. } = node else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Project { input, .. } = *input else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Filter { input, predicates } = *input else {
        return Err(Unsupported.into());
    };
    let mut start = 0;
    let branch = branch(&path, *input, catalog, params, &mut start)?.plan;
    let mut bindings = PhysicalExprBuilder::join(path.fields.iter().map(Vec::as_slice).collect());
    let predicates = predicates
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<_, _>>()?;
    params.extend(bindings.parameter_types());
    let (i, key) = path.result;
    let slot = path.fields[..i].iter().map(Vec::len).sum::<usize>()
        + path.fields[i]
            .iter()
            .position(|&id| id == key)
            .ok_or(Unsupported)?;
    let ty = branch.output.column(slot).ok_or(Unsupported)?.clone();
    let root = Node::Projection {
        input: Box::new(Node::Filter {
            input: Box::new(branch.root),
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
        }),
        expressions: Projection::from_items(vec![ProjectionItem::Forward(InputSlot(slot))], 0),
    };
    Ok(Input {
        source: Inner::Query(Box::new(PhysicalPlan {
            root,
            output: RowLayout::new(vec![ty]),
        })),
        columns: vec![],
        slots: vec![1],
        origin: ColumnOrigin::default(),
    })
}

pub(super) fn semi<T, I>(
    probe: Inner<T, I>,
    candidate: Node<T, I>,
    slot: InputSlot,
    columns: Vec<ColumnDesc>,
) -> Result<Node<T, I>, Unsupported> {
    let Inner::Query(plan) = probe else {
        return Err(Unsupported);
    };
    let width = columns.len();
    Ok(Node::Join {
        outer: Box::new(plan.root),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: candidate,
            output: RowLayout::new(columns),
        })),
        method: JoinMethod::HashRightSemi {
            keys: vec![(InputSlot(0), slot)],
            widths: (1, width),
        },
        condition: condition(JoinOutput::Semi),
    })
}
