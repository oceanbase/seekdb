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

//! Bind the selected DELETE partition list in storage order. The
//! semi join consumes only row presence, so the child needs no output.
use super::{InvalidPlan, PlanCatalog};
use expression_builder::PhysicalExprBuilder;
use optimizer::{LogicalOperator, Unsupported, physical_planner::partition_exists::DeleteProbe};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    PrimaryKeySelection, PrimaryScan, Projection, ScanAccess,
};
use sql_types::RowLayout;

fn read<T, I>(table: T) -> Node<T, I> {
    Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    }
}
fn zero_columns<T, I>(input: Node<T, I>) -> PhysicalPlan<T, I> {
    PhysicalPlan {
        root: Node::Projection {
            input: Box::new(input),
            expressions: Projection::Prefix(0),
        },
        output: RowLayout::new(vec![]),
    }
}
fn nested<T, I>(outer: Node<T, I>, inner: PhysicalPlan<T, I>, lateral: bool) -> Node<T, I> {
    Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(inner)),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            lateral,
            parent_width: 0,
            left_nulls: None,
            on_probes: vec![],
            predicates: Default::default(),
            reuse: if lateral {
                InnerReuse::Scan
            } else {
                InnerReuse::Materialize
            },
            output: if lateral {
                JoinOutput::Matches
            } else {
                JoinOutput::Semi
            },
        },
    }
}
fn scan<C: PlanCatalog>(
    catalog: &mut C,
    input: &LogicalOperator<'_>,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let LogicalOperator::Scan { table, .. } = input else {
        return Err(Unsupported.into());
    };
    Ok(read(catalog.take_table(table, &[])?.handle))
}
fn probe<C: PlanCatalog>(
    catalog: &mut C,
    source: &LogicalOperator<'_>,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    use LogicalOperator::*;
    let Join { left, right, .. } = source else {
        return scan(catalog, source);
    };
    let outer = scan(catalog, left)?;
    let Inline { input, .. } = right.as_ref() else {
        return Err(Unsupported.into());
    };
    let (projection, limit) = match input.as_ref() {
        Limit { input, limit } => (input.as_ref(), Some(*limit)),
        other => (other, None),
    };
    let Project { input, .. } = projection else {
        return Err(Unsupported.into());
    };
    let mut child = zero_columns(scan(catalog, input)?);
    if let Some(limit) = limit {
        child.root = Node::Limit {
            input: Box::new(child.root),
            count: limit.count.unwrap_or(u64::MAX),
            offset: limit.offset,
        };
    }
    Ok(nested(outer, child, true))
}

pub(super) fn bind<C: PlanCatalog>(
    catalog: &mut C,
    choice: &DeleteProbe,
    target: &C::Table,
    columns: &[u64],
    source: &LogicalOperator<'_>,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    if choice.leaves.is_empty() {
        return Err(InvalidPlan::MissingStrategy("DELETE partitions").into());
    }
    let test = PhysicalExprBuilder::join(vec![columns]).predicate(&choice.predicate)?;
    let leaves = choice
        .leaves
        .iter()
        .map(|&position| catalog.bind_leaf(target, position))
        .collect::<Result<Vec<_>, _>>()?;
    catalog.observe_write_partitions(target, &leaves)?;
    let children = leaves
        .into_iter()
        .map(|leaf| Node::Filter {
            input: Box::new(read(leaf)),
            predicates: physical_expr::ExpressionGroup::predicates(vec![test.clone()]),
        })
        .collect();
    Ok(nested(
        Node::Append { children },
        zero_columns(probe(catalog, source)?),
        false,
    ))
}
