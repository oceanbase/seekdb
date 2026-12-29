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

//! Bind a lifted optional scan to its parent.
use super::{LogicalOperator, PlanCatalog};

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
    catalog.input_width(table)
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
