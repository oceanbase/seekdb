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

//! Bind aggregate inputs to the order provided by their source.
use super::{LogicalOperator, PlanCatalog, ProjectionSpec};
use query::{ColumnRef, Expr, Var};

fn column(e: &Expr) -> Option<&Var> {
    match e {
        Expr::Column(ColumnRef::Column(var)) => Some(var),
        _ => None,
    }
}

/// Return simple keys for which a change of comparison order preserves
/// both the partition and the semantics of each projected expression.
fn simple_keys(spec: &ProjectionSpec<'_>) -> Option<Vec<Expr>> {
    if spec.group_keys.len() < 2
        || spec.lock.is_some()
        || !spec.group_sets.is_empty()
        || spec.distinct
        || !spec.having.is_empty()
        || !spec.group_parameters.is_empty()
        || spec
            .projection
            .iter()
            .any(|t| t.expression.contains_window())
    {
        return None;
    }
    spec.group_keys
        .iter()
        .map(|k| {
            let e = match &k.expression {
                Expr::OutputRef { index, .. } => &spec.projection.get(index.0)?.expression,
                e => e,
            };
            column(e).map(|_| e.clone())
        })
        .collect()
}

/// An inner merge emits equal values on both sides. Retain the first
/// syntactic representative of a group, even if it is on the right.
pub(super) fn merge_order(spec: &mut ProjectionSpec<'_>, pairs: Vec<(Expr, Expr)>) {
    let Some(groups) = simple_keys(spec) else {
        return;
    };
    for (lhs, rhs) in pairs {
        let mut matching = groups
            .iter()
            .enumerate()
            .filter(|(_, g)| **g == lhs || **g == rhs);
        let Some((_, key)) = matching.next() else {
            break;
        };
        spec.group_path.push(key.clone());
        spec.dependent_keys.extend(matching.map(|(i, _)| i));
    }
}

pub(super) fn derived_path(node: &LogicalOperator<'_>, spec: &mut ProjectionSpec<'_>) {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return;
    };
    let LogicalOperator::Order { input, keys, .. } = input.as_ref() else {
        return;
    };
    let LogicalOperator::Project { columns, .. } = input.as_ref() else {
        return;
    };
    let Some(groups) = simple_keys(spec) else {
        return;
    };
    for key in keys {
        if key.descending || key.nulls_first || key.comparison != Default::default() {
            break;
        }
        let Some(slot) = optimizer::key_output(columns, &key.expression) else {
            break;
        };
        let Some(group) = groups.iter().find(|e| {
            column(e).is_some_and(|var| match var.identity {
                query::ColumnIdentity::Output(index) => index.0 == slot,
                _ => var.catalog_id().is_some_and(|id| id.0 == slot as u64 + 1),
            })
        }) else {
            break;
        };
        spec.group_path.push(group.clone());
    }
}

pub(super) fn scan_width<C: PlanCatalog>(node: &LogicalOperator<'_>, catalog: &C) -> Option<usize> {
    let LogicalOperator::Inline { input, .. } = node else {
        return None;
    };
    let LogicalOperator::Project { input, .. } = &**input else {
        return None;
    };
    let LogicalOperator::Scan { table, .. } = &**input else {
        return None;
    };
    catalog.scan_width(table)
}

/// For a single expected pass, forward the scan directly to the loop.
/// Lifting a derived key across null extension is valid only if it yields
/// NULL on an all-null input. COALESCE of bare columns has this property.
pub(super) fn lift_optional<T, I>(
    root: &mut physical_plan::Operator<T, I>,
    width: usize,
    right: usize,
) -> Option<()> {
    use physical_plan::{
        Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node, Projection,
        ProjectionItem as Item,
    };
    use physical_expr::{InputSlot, PhysicalExprKind as Kind};
    let Node::Join {
        inner,
        condition: c,
        method: JoinMethod::NestedLoop { probe: None },
        ..
    } = root
    else {
        return None;
    };
    if c.lateral
        || c.left_nulls.is_some()
        || c.parent_width != 0
        || !matches!(c.output, JoinOutput::PreserveLeft { .. })
        || !c.on_probes.is_empty()
    {
        return None;
    }
    let Inner::Query(plan) = inner else {
        return None;
    };
    let Node::Projection {
        input,
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
    } = &mut plan.root
    else {
        return None;
    };
    super::shape::full_scan(input)?;
    let mut output = (0..width)
        .map(|i| Item::Forward(InputSlot(i)))
        .collect::<Vec<_>>();
    for item in items {
        output.push(match item {
            Item::Forward(slot) if slot.0<right=>Item::Forward(InputSlot(width+slot.0)),
            Item::Compute{expr,result_type} if matches!(expr.kind(),Kind::FirstNonNull{inputs,..} if inputs.iter().all(|e|e.input_slot().is_some())) => Item::Compute{
                expr:super::lateral_join::remap(expr,&|i| (i<right).then_some(width+i))?,
                result_type:result_type.clone(),
            },
            _=>return None,
        });
    }
    let Node::Scan { table, .. } = std::mem::replace(&mut **input, Node::OneRow) else {
        unreachable!()
    };
    *inner = Inner::Table(table);
    c.predicates = Default::default();
    c.reuse = InnerReuse::Scan;
    c.output = JoinOutput::PreserveLeft { null_width: right };
    *root = Node::Projection {
        input: Box::new(std::mem::replace(root, Node::OneRow)),
        expressions: Projection::from_items(output, 0),
    };
    Some(())
}
