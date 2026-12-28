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

//! A LATERAL projection of outer columns over an independent series
//! changes multiplicity only. Evaluate and order the outer targets before
//! the nested loop, retaining DISTINCT above the complete ordered stream.
use super::{lateral_join, product, LogicalPlan, ProjectionSpec};
use physical_expr::InputSlot;
use physical_plan::{
    Inner, InnerReuse, JoinMethod, JoinOutput, Operator, PhysicalPlan, Projection,
    ProjectionItem as Item,
};
use sql_types::{ColumnDesc, RowLayout};

pub(super) fn eligible(node: &LogicalPlan<'_>, spec: &ProjectionSpec<'_>) -> bool {
    if (!spec.distinct && spec.order.is_empty())
        || !spec.filter.is_empty()
        || !spec.final_outputs.is_empty()
        || !spec
            .projection
            .iter()
            .map(|item| &item.expression)
            .chain(spec.order.iter().map(|key| &key.expression))
            .all(query::Expr::is_immutable)
    {
        return false;
    }
    let LogicalPlan::Join { right, .. } = node else {
        return false;
    };
    let LogicalPlan::Inline {
        input,
        lateral: true,
        ..
    } = &**right
    else {
        return false;
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return false;
    };
    // A zero-row probe must suppress evaluation of possibly failing targets.
    matches!(&**input, LogicalPlan::FunctionScan { argument, probes, ordinality: false, .. }
        if probes.is_empty() && product::series_size(argument).is_some_and(|rows| rows > 1))
}

pub(super) fn apply<T, I>(root: &mut Operator<T, I>, slots: &[Vec<u64>]) -> Option<()> {
    let [left, _] = slots else { return None };
    let sort = match &mut *root {
        Operator::Distinct { input, .. } => &mut **input,
        node => &mut *node,
    };
    let Operator::Sort {
        input,
        input_layout,
        presorted: 0,
        window_order: false,
        ..
    } = sort
    else {
        return None;
    };
    let width = input_layout.len();
    let Operator::Projection {
        input: join,
        expressions,
    } = input.as_mut()
    else {
        return None;
    };
    let Projection::Expressions {
        items,
        memo_slots: 0,
        ..
    } = expressions
    else {
        return None;
    };
    let Operator::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    } = join.as_mut()
    else {
        return None;
    };
    if !condition.lateral
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || condition.output != JoinOutput::Matches
        || condition.reuse != InnerReuse::Scan
        || !condition.predicates.is_empty()
        || !condition.on_probes.is_empty()
    {
        return None;
    }
    let Operator::Projection {
        input: bound,
        expressions:
            Projection::Expressions {
                items: forwarded,
                memo_slots: 0,
                ..
            },
    } = &mut inner.root
    else {
        return None;
    };
    let Operator::BindOuter { input: scan } = bound.as_mut() else {
        return None;
    };
    let Operator::FunctionScan {
        functions,
        input: None,
        ordinality: false,
    } = scan.as_ref()
    else {
        return None;
    };
    let [function] = functions.as_slice() else {
        return None;
    };
    if function.width != 1
        || function.has_inputs()
        || !forwarded
            .iter()
            .all(|item| matches!(item, Item::Forward(slot) if slot.0 < left.len()))
    {
        return None;
    }
    // Inputs to the lateral projection are [outer, series]. The parent
    // projection instead sees [outer, forwarded columns].
    let source = |slot: usize| {
        if slot < left.len() {
            return Some(slot);
        }
        let Item::Forward(column) = forwarded.get(slot - left.len())? else {
            return None;
        };
        Some(column.0)
    };
    let targets = items
        .iter()
        .map(|item| {
            Some(match item {
                Item::Forward(slot) => Item::Forward(InputSlot(source(slot.0)?)),
                Item::Constant(_) => item.clone(),
                Item::Compute { expr, result_type } => Item::Compute {
                    expr: lateral_join::remap(expr, &source)?,
                    result_type: result_type.clone(),
                },
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let series = Box::new(PhysicalPlan {
        output: RowLayout::new(vec![ColumnDesc::new(
            function.expression.result_type().clone(),
            false,
        )]),
        root: std::mem::replace(scan.as_mut(), Operator::OneRow),
    });
    *expressions = Projection::from_items(targets, 0);
    *join = std::mem::replace(outer, Box::new(Operator::OneRow));
    *root = product::expand_sorted(std::mem::replace(root, Operator::OneRow), width, series);
    Some(())
}
