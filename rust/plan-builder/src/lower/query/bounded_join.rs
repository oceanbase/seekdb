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

//! Install the selected loop orientation while preserving the SQL output order.
use super::{outer_node, PhysicalExprBuilder, PlanCatalog, Rescan};
use crate::lower::InvalidPlan;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
};
use std::collections::BTreeMap;

/// Bind the two logical ranges in physical input order. The projection
/// restores their SQL order before another join can reference this pair.
pub(super) fn drive_right<C: PlanCatalog>(
    left: Node<C::Table, C::Index>,
    right: Inner<C::Table, C::Index>,
    slots: &[Vec<u64>],
    mut conditions: Vec<query::Predicate>,
    inner: Rescan,
    parameters: &mut BTreeMap<usize, sql_types::SqlType>,
) -> Result<Node<C::Table, C::Index>, C::Error> {
    let [lhs, rhs] = slots else {
        return Err(InvalidPlan::InvalidLoop.into());
    };
    let Node::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    } = left
    else {
        return Err(InvalidPlan::InvalidLoop.into());
    };
    let (reuse, mut bindings) = match inner {
        Rescan::Scan => {
            // Only local references to these two ranges are eligible.
            for predicate in &mut conditions {
                predicate.substitute_columns(&mut |mut var, levels| {
                    if levels != 0 || var.relation.0 > 1 {
                        return None;
                    }
                    var.relation.0 = 1 - var.relation.0;
                    Some(query::Expr::Column(query::ColumnRef::Column(var)))
                });
            }
            (InnerReuse::Scan, PhysicalExprBuilder::join(vec![rhs, lhs]))
        }
        Rescan::Materialize => (
            InnerReuse::Materialize,
            PhysicalExprBuilder::join(vec![lhs, rhs]),
        ),
        _ => return Err(InvalidPlan::InvalidLoop.into()),
    };
    let mut tests = conditions
        .iter()
        .map(|test| bindings.predicate(test))
        .collect::<Result<Vec<_>, _>>()?;
    parameters.extend(bindings.parameter_types());
    let filters = if inner == Rescan::Materialize {
        std::mem::take(&mut tests)
    } else {
        Vec::new()
    };
    let input = Node::Join {
        outer: Box::new(outer_node(right)),
        inner: Inner::Table(table),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse,
            lateral: false,
            output: JoinOutput::Matches,
            left_nulls: None,
            predicates: physical_expr::ExpressionGroup::predicates(tests),
            on_probes: Vec::new(),
            parent_width: 0,
        },
    };
    let items = (rhs.len()..rhs.len() + lhs.len())
        .chain(0..rhs.len())
        .map(|index| ProjectionItem::Forward(physical_expr::InputSlot(index)))
        .collect();
    let mut root = Node::Projection {
        input: Box::new(input),
        expressions: Projection::from_items(items, 0),
    };
    if !filters.is_empty() {
        super::wrap_filter(&mut root, filters);
    }
    Ok(root)
}
