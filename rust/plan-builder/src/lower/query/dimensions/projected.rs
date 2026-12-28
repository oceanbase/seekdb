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

//! Pull a restricted product through a null-rejecting equality. The
//! projected tuple (including any constant fields) must be reconstructed
//! before the next LATERAL input can observe it.
use super::*;

use optimizer::physical_planner::join::projection::Pulled;
pub(in super::super) fn build<C: PlanCatalog>(
    path: Pulled,
    node: LogicalOperator<'_>,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let LogicalOperator::Join {
        left, right: last, ..
    } = node
    else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Join { left: a, right, .. } = *left else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Join { left: b, right, .. } = *right else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Inline {
        input: sub,
        schema,
        alias,
        name,
        ..
    } = *right
    else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Project {
        input: branch,
        columns,
        ..
    } = *sub
    else {
        return Err(Unsupported.into());
    };
    let LogicalOperator::Join {
        left: c, right: d, ..
    } = *branch
    else {
        return Err(Unsupported.into());
    };
    let a = input(*a, &[], &[], &[], catalog, parameters)?;
    let b = input(*b, &[], &[], &[], catalog, parameters)?;
    let c = input(*c, &[], &[], &[], catalog, parameters)?;
    let d = input(*d, &[], &[], &[], catalog, parameters)?;
    let mut layout = Vec::new();
    d.append_columns(&mut layout)?;
    let restricted = |source, slots: &[u64], test: &Predicate| -> Result<_, C::Error> {
        let predicate = PhysicalExprBuilder::join(vec![slots]).predicate(test)?;
        Ok(Node::Filter {
            input: Box::new(outer_node(source)),
            predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
        })
    };
    let left = restricted(b.source, &b.slots, &path.propagated)?;
    let right = restricted(d.source, &d.slots, &path.filter)?;
    let pair = product(left, plan(right, layout), vec![]);
    let probe = product(pair, a.source, vec![]);
    let field = |slots: &[u64], id| slots.iter().position(|&v| v == id).ok_or(Unsupported);
    let start_a = b.slots.len() + d.slots.len();
    let start_c = start_a + a.slots.len();
    let root = Node::Join {
        outer: Box::new(probe),
        inner: c.source,
        condition: condition(vec![
            PhysicalExprBuilder::join(vec![&b.slots, &d.slots, &a.slots, &c.slots])
                .predicate(&path.recheck)?,
        ]),
        method: JoinMethod::Hash {
            outer: vec![InputSlot(start_a + field(&a.slots, path.probe)?)],
            inner: InputSlot(field(&c.slots, path.build)?),
        },
    };
    let forward = |i| ProjectionItem::Forward(InputSlot(i));
    let mut items = (start_a..start_c)
        .chain(0..b.slots.len())
        .map(forward)
        .collect::<Vec<_>>();
    for t in &columns {
        items.push(match &t.expression {
            Expr::SignedInteger { value, .. } => {
                ProjectionItem::Constant(values::ScalarValue::bigint(*value))
            }
            Expr::Column(ColumnRef::Column(v)) => {
                let id = v.catalog_id().ok_or(Unsupported)?.0;
                forward(if v.relation.0 == 0 {
                    start_c + field(&c.slots, id)?
                } else {
                    b.slots.len() + field(&d.slots, id)?
                })
            }
            _ => return Err(Unsupported.into()),
        })
    }
    let prefix = Node::Projection {
        input: Box::new(root),
        expressions: Projection::from_items(items, 0),
    };
    let mut slots = vec![a.slots, b.slots, (1..=columns.len() as u64).collect()];
    let last = input(*last, &[], &slots, &[], catalog, parameters)?;
    slots.push(last.slots);
    let mut bind = condition(vec![]);
    bind.lateral = true;
    let joined = Node::Join {
        outer: Box::new(prefix),
        inner: last.source,
        condition: bind,
        method: JoinMethod::NestedLoop { probe: None },
    };
    let origin = ColumnOrigin {
        alias,
        schema,
        table: name,
        ..Default::default()
    };
    Ok((joined, slots, vec![a.origin, b.origin, origin, last.origin]))
}
