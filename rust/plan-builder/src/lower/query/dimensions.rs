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
use super::{
    ColumnOrigin, LogicalOperator, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported,
    access, input, outer_node, product,
};
use physical_expr::{InputSlot, PhysicalExpr};
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
    Projection, ProjectionItem,
};
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex};
use sql_types::{RowLayout, SqlType};
use std::{collections::BTreeMap, sync::Arc};

mod indexed;
pub(super) mod nullable;
pub(super) mod optional;
pub(super) mod preserved;
pub(super) mod projected;
pub(super) mod propagate;

use optimizer::physical_planner::join::projection::{Dimensions, Fixed, LoopQuals, join_key};

pub(super) fn build<C: PlanCatalog>(
    path: Dimensions,
    mut node: LogicalOperator<'_>,
    spec: &mut ProjectionSpec<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let mut leaves = Vec::new();
    while let LogicalOperator::Join { left, right, .. } = node {
        leaves.push(*right);
        node = *left;
    }
    leaves.push(node);
    let mut origins = Vec::new();
    let mut slots = Vec::new();
    let mut sources = Vec::new();
    let mut layouts = Vec::new();
    for leaf in leaves.into_iter().rev() {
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
    for (i, p) in path.filters {
        let scan = outer_node(sources[i].take().ok_or(Unsupported)?);
        let filtered = Node::Filter {
            input: Box::new(scan),
            predicates: physical_expr::ExpressionGroup::predicates(vec![bind_predicate(p, &[i])?]),
        };
        sources[i] = Some(plan(filtered, layouts[i].clone()));
    }
    let lookup = if let Some(index) = path.lookup {
        let Some(Inner::Table(table)) = &sources[0] else {
            return Err(Unsupported.into());
        };
        Some(indexed::lookup(catalog, table, index, path.build, &slots)?)
    } else {
        None
    };
    let mut take = |i: usize| sources[i].take().ok_or(Unsupported);
    let b = path.build;
    let (a_id, b_id) = join_key(&path.key, b).ok_or(Unsupported)?;
    let slot = |i: usize, id: u64| {
        slots[i]
            .iter()
            .position(|&n| n == id)
            .map(InputSlot)
            .ok_or(Unsupported)
    };
    let (root, order) = if let Some(lookup) = lookup {
        let Inner::Table(table) = take(0)? else {
            return Err(Unsupported.into());
        };
        let (driver, order) = lookup.apply(table, &mut take, &layouts)?;
        let root = if slots.len() == 4 {
            Node::Join {
                outer: Box::new(driver),
                inner: take(b)?,
                method: JoinMethod::Hash {
                    outer: vec![InputSlot(
                        slots[2].len() + slots[3].len() + slot(0, a_id)?.0,
                    )],
                    inner: slot(b, b_id)?,
                },
                condition: condition(vec![bind_predicate(path.key, &order)?]),
            }
        } else {
            driver
        };
        (root, order)
    } else {
        let hash = Node::Join {
            outer: Box::new(outer_node(take(0)?)),
            inner: take(b)?,
            method: JoinMethod::Hash {
                outer: vec![slot(0, a_id)?],
                inner: slot(b, b_id)?,
            },
            condition: condition(vec![bind_predicate(path.key, &[0, b])?]),
        };
        let (outer, inner, order) = if slots.len() == 4 {
            let small = product(outer_node(take(2)?), take(3)?, vec![]);
            let columns = layouts[0].iter().chain(&layouts[b]).cloned().collect();
            (small, plan(hash, columns), vec![2, 3, 0, b])
        } else {
            (hash, take(3 - b)?, vec![0, b, 3 - b])
        };
        let root = product(outer, inner, vec![bind_predicate(path.residual, &order)?]);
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
        Node::Projection {
            input: Box::new(root),
            expressions: Projection::from_items(items, 0),
        },
        slots,
        origins,
    ))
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
    Node::Join {
        outer: Box::new(outer),
        inner,
        method: JoinMethod::NestedLoop { probe: None },
        condition: condition(predicates),
    }
}

// After pulling up required projections, a product can have multiple
// fixed integer keys. Apply these restrictions to the scans themselves
// and test comparisons against earlier inputs at the first possible join.
pub(super) fn build_fixed<C: PlanCatalog>(
    mut node: LogicalOperator<'_>,
    spec: &mut ProjectionSpec<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
    mut restrictions: Option<LoopQuals>,
    fixed: Option<Fixed>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let mut leaves = Vec::new();
    while let LogicalOperator::Join { left, right, .. } = node {
        leaves.push(*right);
        node = *left;
    }
    leaves.push(node);
    let mut origins = Vec::new();
    let mut slots = Vec::new();
    let mut root = None;
    let mut drivers = Vec::new();
    let mut indexes = fixed.map(|plan| plan.indexes);
    for (i, leaf) in leaves.into_iter().rev().enumerate() {
        let local = match &mut restrictions {
            Some(by_scan) => std::mem::take(&mut by_scan.local[i]),
            None => spec
                .filter
                .extract_if(.., |p| product::local_filter(p) == Some(i))
                .collect(),
        };
        let scan = input(leaf, &[], &[], &[], catalog, parameters)?;
        let mut columns = Vec::new();
        scan.append_columns(&mut columns)?;
        let mut source = scan.source;
        if !local.is_empty() {
            let mut path = outer_node(source);
            if let Some((index, key)) = indexes
                .as_mut()
                .and_then(|paths| paths.get_mut(i))
                .and_then(Option::take)
            {
                let Node::Scan { table, access } = &mut path else {
                    return Err(Unsupported.into());
                };
                *access = physical_plan::ScanAccess::Secondary {
                    index: catalog.bind_index(table, index)?,
                    key: physical_plan::IndexSearch::Point(key),
                };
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
                Node::Filter {
                    input: Box::new(path),
                    predicates: physical_expr::ExpressionGroup::predicates(predicates),
                },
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
                let mut bindings =
                    PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
                let predicates = spec
                    .filter
                    .extract_if(.., |p| {
                        restrictions
                            .as_ref()
                            .is_some_and(|q| q.local.len() == i + 1)
                            || access::prefix_filter(p, i + 1)
                    })
                    .map(|p| bindings.predicate(&p))
                    .collect::<Result<_, _>>()?;
                parameters.extend(bindings.parameter_types());
                let mut joined = product(outer, source, predicates);
                if restrictions.as_ref().is_some_and(|q| q.materialize) {
                    if let Node::Join { condition, .. } = &mut joined {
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
