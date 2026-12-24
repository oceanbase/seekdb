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

//! Factor independent restrictions out of a product on the nullable side
//! of a RIGHT JOIN. If the following LEFT JOIN has a strict key from B,
//! it cannot match a missing B and may be applied before the product.
//!
//! ((A JOIN B ON f(B)) RIGHT C ON g(A)) LEFT D ON B.k = D.k
//!   => C LEFT ((filter(B) LEFT D) CROSS filter(A)) ON true
use super::*;

fn restriction(p: &Predicate, range: usize) -> bool {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return false;
    };
    let local = |e: &Expr| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==range);
    let constant = |e: &Expr| !e.depends_on_row() && !e.references_outer() && !e.uses_parameter();
    p.is_immutable()
        && access::key_comparison(*operator) == Some(Comparison::Eq)
        && ((local(left) && constant(right)) || (local(right) && constant(left)))
}

fn eligible_scan(node: &LogicalPlan<'_>, index: usize) -> bool {
    matches!(node,LogicalPlan::Scan{table,relation,lock:None} if relation.0==index && table.sampling.is_none() && table.index_hints.is_none())
}

pub(in super::super) fn eligible(mut node: &LogicalPlan<'_>) -> bool {
    for (index, expected) in [
        (3, JoinKind::Left),
        (2, JoinKind::Right),
        (1, JoinKind::Inner),
    ] {
        let LogicalPlan::Join {
            left,
            right,
            kind,
            on_probes,
            conditions,
            lock: None,
        } = node
        else {
            return false;
        };
        let [test] = conditions.as_slice() else {
            return false;
        };
        if !on_probes.is_empty() || *kind != expected || !eligible_scan(right, index) {
            return false;
        }
        let safe = match expected {
            JoinKind::Left => access::hash_equality(test, RelationIndex(index))
                .is_some_and(|(v, _)| v.relation.0 == 1),
            JoinKind::Right => restriction(test, 0),
            JoinKind::Inner => restriction(test, 1),
            _ => false,
        };
        if !safe {
            return false;
        }
        node = left;
    }
    eligible_scan(node, 0)
}

pub(in super::super) fn build<C: PlanCatalog>(
    mut node: LogicalPlan<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let mut predicates = Vec::new();
    let mut leaves = Vec::new();
    while let LogicalPlan::Join {
        left,
        right,
        mut conditions,
        ..
    } = node
    {
        predicates.push(conditions.pop().ok_or(Unsupported)?);
        leaves.push(*right);
        node = *left;
    }
    leaves.push(node);
    let [key, a_filter, b_filter] = predicates.as_slice() else {
        return Err(Unsupported.into());
    };
    let mut scans = Vec::new();
    let mut slots = Vec::new();
    let mut origins = Vec::new();
    let mut columns = Vec::new();
    for (i, leaf) in leaves.into_iter().rev().enumerate() {
        let scan = input(leaf, &[], &[], &[], catalog, parameters)?;
        let mut output = vec![];
        scan.append_columns(&mut output)?;
        let mut source = scan.source;
        if let Some(filter) = [a_filter, b_filter].get(i) {
            let mut layout = vec![&[][..]; i];
            layout.push(&scan.slots);
            let test = PhysicalExprBuilder::join(layout).predicate(filter)?;
            source = plan(
                Node::Filter {
                    input: Box::new(outer_node(source)),
                    predicates: physical_plan::ExpressionGroup::predicates(vec![test]),
                },
                output.clone(),
            );
        }
        scans.push(source);
        columns.push(output);
        slots.push(scan.slots);
        origins.push(scan.origin);
    }
    let [a, b, c, d] = scans.try_into().map_err(|_| Unsupported)?;
    let [a_cols, mut branch, _, mut d_cols] = columns.try_into().map_err(|_| Unsupported)?;
    let layout = vec![&[][..], slots[1].as_slice(), &[], slots[3].as_slice()];
    let test = PhysicalExprBuilder::join(layout).predicate(key)?;
    let mut optional = condition(vec![test]);
    optional.output = JoinOutput::PreserveLeft {
        null_width: d_cols.len(),
    };
    let joined = Node::Join {
        outer: Box::new(outer_node(b)),
        inner: d,
        condition: optional,
        method: JoinMethod::NestedLoop { probe: None },
    };
    let cross = product(joined, a, vec![]);
    for col in &mut d_cols {
        col.nullable = true;
    }
    branch.extend(d_cols);
    branch.extend(a_cols);
    let mut preserved = condition(vec![]);
    preserved.output = JoinOutput::PreserveLeft {
        null_width: branch.len(),
    };
    preserved.reuse = InnerReuse::Materialize;
    let root = Node::Join {
        outer: Box::new(outer_node(c)),
        inner: plan(cross, branch),
        condition: preserved,
        method: JoinMethod::NestedLoop { probe: None },
    };
    let mut starts = [0; 4];
    let mut width = 0;
    for i in [2, 1, 3, 0] {
        starts[i] = width;
        width += slots[i].len();
    }
    let items = slots
        .iter()
        .zip(starts)
        .flat_map(|(fields, start)| {
            (start..start + fields.len()).map(|i| ProjectionItem::Forward(InputSlot(i)))
        })
        .collect();
    Ok((
        Node::Projection {
            input: Box::new(root),
            expressions: Projection::from_items(items, 0),
        },
        slots,
        origins,
    ))
}
