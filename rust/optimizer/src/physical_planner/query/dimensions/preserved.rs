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

//! Drive a RIGHT JOIN from its single preserved constant row. Push the
//! resulting restriction through the preserved spine only. Tests of a
//! nullable prefix stay on that completed prefix, above null extension.
use physical_plan::OperatorKind;
use super::*;

pub(in super::super) fn request(node: &LogicalPlan<'_>) -> Option<Predicate> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Right,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = right.as_ref()
    else {
        return None;
    };
    let LogicalPlan::Project { input, columns, .. } = input.as_ref() else {
        return None;
    };
    let [field] = columns.as_slice() else {
        return None;
    };
    if !matches!(**input, LogicalPlan::OneRow)
        || !matches!(field.expression, Expr::SignedInteger { .. })
        || !on_probes.is_empty()
    {
        return None;
    }
    let [p] = conditions.as_slice() else {
        return None;
    };
    let mut pred = p.clone();
    let Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    } = &mut pred
    else {
        return None;
    };
    access::key_comparison(*operator)?;
    let mut spine = left.as_ref();
    let mut count = 1;
    while let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner | JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
    } = spine
    {
        if !on_probes.is_empty()
            || conditions.iter().any(|p| !p.is_immutable())
            || !matches!(
                right.as_ref(),
                LogicalPlan::Scan { lock: None, .. } | LogicalPlan::Inline { lateral: false, .. }
            )
        {
            return None;
        }
        spine = left;
        count += 1;
    }
    if count < 3
        || !matches!(
            spine,
            LogicalPlan::Scan {
                relation: RelationIndex(0),
                lock: None,
                ..
            }
        )
    {
        return None;
    }
    let replaces = |e: &Expr| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==count && matches!(v.identity,query::ColumnIdentity::Output(query::OutputOrdinal(0))));
    let (slot, base) = if replaces(a) {
        (a, b)
    } else if replaces(b) {
        (b, a)
    } else {
        return None;
    };
    if !matches!(base,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0)
        || slot.sql_type()? != field.expression.sql_type()?
    {
        return None;
    }
    *slot = field.expression.clone();
    Some(pred)
}

fn prior(e: &Expr, limit: usize) -> bool {
    match e {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 < limit,
        Expr::Predicate(p) => !p.any_child(|arg| !prior(arg, limit)),
        Expr::SignedInteger { .. } | Expr::Boolean(_) | Expr::Null => true,
        _ => false,
    }
}

pub(in super::super) fn build<C: PlanCatalog>(
    node: LogicalPlan<'_>,
    restriction: Predicate,
    catalog: &mut C,
    parameters: &mut BTreeMap<usize, SqlType>,
) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
    let LogicalPlan::Join {
        mut left, right, ..
    } = node
    else {
        return Err(Unsupported.into());
    };
    let mut local = Vec::new();
    let mut buffer_prefix = false;
    if let LogicalPlan::Join {
        kind: JoinKind::Inner,
        left: prior_input,
        right,
        conditions,
        ..
    } = left.as_mut()
    {
        if let LogicalPlan::Scan {
            relation, table, ..
        } = right.as_ref()
        {
            if conditions
                .iter()
                .all(|p| !p.any_child(|e| !prior(e, relation.0)))
            {
                local = std::mem::take(conditions);
                buffer_prefix = prefix_rows(prior_input, catalog)?
                    .zip(catalog.estimated_rows(table)?)
                    .is_some_and(|(n, m)| n < m);
            }
        }
    }
    let mut filters = vec![restriction];
    let mut columns = vec![];
    let (mut prefix, mut slots, mut origins) = super::super::join_tree(
        *left,
        &[],
        &mut filters,
        catalog,
        parameters,
        super::super::JoinRequest {
            output_columns: Some(&mut columns),
            ..Default::default()
        },
    )?;
    if !filters.is_empty() {
        return Err(Unsupported.into());
    }
    if !local.is_empty() {
        let Node { kind: OperatorKind::Join { outer, .. }, .. } = &mut prefix else {
            return Err(Unsupported.into());
        };
        let mut bindings =
            PhysicalExprBuilder::join(slots[..slots.len() - 1].iter().map(Vec::as_slice).collect());
        let predicates = local
            .iter()
            .map(|p| bindings.predicate(p))
            .collect::<Result<_, _>>()?;
        let input = std::mem::replace(outer, Box::new(Node::draft(OperatorKind::OneRow)));
        **outer = Node::draft(OperatorKind::Filter { input, predicates: physical_expr::ExpressionGroup::predicates(predicates)});
    }
    if buffer_prefix {
        prefix = reverse(prefix, &columns, slots.last().ok_or(Unsupported)?.len());
    }
    let row = input(*right, &[], &[], &[], catalog, parameters)?;
    let mut top = condition(vec![]);
    top.output = JoinOutput::PreserveLeft {
        null_width: columns.len(),
    };
    let items = (row.slots.len()..row.slots.len() + columns.len())
        .chain(0..row.slots.len())
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    let join = Node::draft(OperatorKind::Join {
        outer: Box::new(outer_node(row.source)),
        inner: plan(prefix, columns),
        method: JoinMethod::NestedLoop { probe: None },
        condition: top,
    });
    slots.push(row.slots);
    origins.push(row.origin);
    Ok((
        Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(items, 0),
        }),
        slots,
        origins,
    ))
}

// Cost a sequence of optional products after the leading inequality.
// The empty input of a constant-false join contributes one null row.
fn prefix_rows<C: PlanCatalog>(
    mut node: &LogicalPlan<'_>,
    catalog: &C,
) -> Result<Option<f32>, C::Error> {
    let mut multiplier = 1.;
    while let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Left,
        ..
    } = node
    {
        match right.as_ref() {
            LogicalPlan::Scan { table, .. } => {
                let Some(n) = catalog.estimated_rows(table)? else {
                    return Ok(None);
                };
                multiplier *= n.max(1.);
            }
            LogicalPlan::Inline { input, .. } if matches!(input.as_ref(),LogicalPlan::Project{input,..} if matches!(**input, LogicalPlan::OneRow)) =>
                {}
            _ => return Ok(None),
        }
        node = left;
    }
    let LogicalPlan::Scan { table, .. } = node else {
        return Ok(None);
    };
    Ok(catalog
        .estimated_rows(table)?
        .map(|n| (n / 3.).round_ties_even().max(1.) * multiplier))
}

fn reverse<T, I>(root: Node<T, I>, cols: &[sql_types::ColumnDesc], width: usize) -> Node<T, I> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Table(right),
        method: JoinMethod::NestedLoop { probe: None },
        mut condition,
    }, .. } = root
    else {
        return root;
    };
    if condition.output != JoinOutput::Matches
        || !condition.predicates.is_empty()
        || condition.lateral
        || !condition.on_probes.is_empty()
    {
        return Node::draft(OperatorKind::Join {
            outer,
            inner: Inner::Table(right),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        });
    }
    let n = cols.len() - width;
    condition.reuse = InnerReuse::Materialize;
    let input = Node::draft(OperatorKind::Join {
        outer: Box::new(outer_node(Inner::Table(right))),
        inner: plan(*outer, cols[..n].to_vec()),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    });
    let items = (width..cols.len())
        .chain(0..width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::draft(OperatorKind::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(items, 0),
    })
}
