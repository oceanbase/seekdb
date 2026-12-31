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
//! changes multiplicity only. Immutable keys may be sorted first. Other
//! keys must be evaluated on every row of the expanded stream.
use physical_plan::OperatorKind;
use super::{lateral_join, product, LogicalPlan, ProjectionSpec};
use physical_expr::InputSlot;
use physical_plan::{
    Inner, InnerReuse, JoinMethod, JoinOutput, Operator, PhysicalPlan, Projection,
    ProjectionItem as Item,
};
use sql_types::{ColumnDesc, RowLayout};

pub(super) enum Strategy {
    SortOuter,
    ReplaySeries,
}

pub(super) fn strategy(
    node: &LogicalPlan<'_>,
    spec: &ProjectionSpec<'_>,
    materialize_budget: Option<usize>,
) -> Option<Strategy> {
    if (!spec.distinct && spec.order.is_empty())
        || !spec.filter.is_empty()
        || !spec.final_outputs.is_empty()
    {
        return None;
    }
    let LogicalPlan::Join { right, .. } = node else {
        return None;
    };
    let LogicalPlan::Inline {
        input,
        lateral: true,
        ..
    } = &**right
    else {
        return None;
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return None;
    };
    let LogicalPlan::FunctionScan {
        argument,
        probes,
        ordinality: false,
        ..
    } = &**input
    else {
        return None;
    };
    let rows = product::series_size(argument)?;
    // A zero-row probe must suppress evaluation of possibly failing targets.
    if !probes.is_empty() || rows <= 1 {
        return None;
    }
    if spec
        .projection
        .iter()
        .map(|item| &item.expression)
        .chain(spec.order.iter().map(|key| &key.expression))
        .all(query::Expr::is_immutable)
    {
        return Some(Strategy::SortOuter);
    }
    // The materialized row vector starts with four slots and doubles.
    // Use its capacity so a series just beyond a growth boundary still fits.
    let capacity = rows.max(4).checked_next_power_of_two()?;
    super::scan_cost::fits_buffer(capacity as f32, 8, 1, materialize_budget?)
        .then_some(Strategy::ReplaySeries)
}

pub(super) fn apply<T, I>(
    root: &mut Operator<T, I>,
    slots: &[Vec<u64>],
    strategy: Strategy,
) -> Option<()> {
    let [left, _] = slots else { return None };
    let sort = match &mut *root {
        Operator { kind: OperatorKind::Distinct { input, .. }, .. } => &mut **input,
        node => &mut *node,
    };
    let Operator { kind: OperatorKind::Sort {
        input,
        input_layout,
        presorted: 0,
        window_order: false,
        ..
    }, .. } = sort
    else {
        return None;
    };
    let width = input_layout.len();
    let Operator { kind: OperatorKind::Projection {
        input: join,
        expressions,
    }, .. } = input.as_mut()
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
    let Operator { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::NestedLoop { probe: None },
        condition,
    }, .. } = join.as_mut()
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
    let Operator { kind: OperatorKind::Projection {
        input: bound,
        expressions:
            Projection::Expressions {
                items: forwarded,
                memo_slots: 0,
                ..
            },
    }, .. } = &mut inner.root
    else {
        return None;
    };
    let Operator { kind: OperatorKind::BindOuter { input: scan }, .. } = bound.as_mut() else {
        return None;
    };
    let Operator { kind: OperatorKind::FunctionScan {
        functions,
        input: None,
        ordinality: false,
    }, .. } = scan.as_ref()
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
                Item::Constant(..) => item.clone(),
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
        root: std::mem::replace(scan.as_mut(), Operator::draft(OperatorKind::OneRow)),
    });
    *expressions = Projection::from_items(targets, 0);
    match strategy {
        Strategy::SortOuter => {
            *join = std::mem::replace(outer, Box::new(Operator::draft(OperatorKind::OneRow)));
            *root =
                product::expand_sorted(std::mem::replace(root, Operator::draft(OperatorKind::OneRow)), width, series);
        }
        Strategy::ReplaySeries => {
            // Only the independent integer series is shared. The parent
            // projection still sees every match, in the original order.
            *inner = series;
            condition.lateral = false;
            condition.reuse = InnerReuse::Materialize;
        }
    }
    Some(())
}
