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

use super::{Input, PhysicalExprBuilder, PlanCatalog};
use optimizer::physical_planner::join::sequence::Step;
use physical_plan::{
    Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan,
};
use sql_types::RowLayout;

fn seek<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    point: Option<(sql_types::Oid, values::ScalarValue)>,
) -> Result<(), C::Error> {
    if let Some((index, value)) = point {
        let Node::Scan { table, access } = node else {
            return Err(optimizer::Unsupported.into());
        };
        *access = physical_plan::ScanAccess::Secondary {
            index: catalog.bind_index(table, index)?,
            key: physical_plan::IndexSearch::Point(value),
        };
    }
    Ok(())
}
pub(super) fn build<C: PlanCatalog>(
    step: Step,
    catalog: &C,
    mut outer: Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    inner: Input<C::Table, C::Index>,
    gate: Option<Gate<C::Table, C::Index>>,
    mut prefix: Vec<sql_types::ColumnDesc>,
    repeated_key: bool,
) -> Result<(Node<C::Table, C::Index>, Vec<u64>, super::ColumnOrigin), C::Error> {
    let mut columns = Vec::new();
    inner.append_columns(&mut columns)?;
    if let Some(p) = step.left {
        seek(catalog, &mut outer, step.outer)?;
        let mut bindings = PhysicalExprBuilder::join(slots.iter().map(Vec::as_slice).collect());
        outer = Node::Filter {
            input: Box::new(outer),
            predicates: physical_expr::ExpressionGroup::predicates(vec![bindings.predicate(&p)?]),
        };
    }
    let mut layout = vec![&[][..]; slots.len()];
    layout.push(&inner.slots);
    let mut bindings = PhysicalExprBuilder::join(layout);
    let mut scan = super::outer_node(inner.source);
    seek(catalog, &mut scan, step.inner)?;
    let right = Node::Filter {
        input: Box::new(scan),
        predicates: physical_expr::ExpressionGroup::predicates(vec![
            bindings.predicate(&step.right)?,
        ]),
    };
    if gate.is_some() {
        prefix.extend_from_slice(&columns);
    }
    let root = Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: right,
            output: RowLayout::new(columns),
        })),
        condition: JoinCondition {
            // For an inner pair many occurrences of the selected key
            // would otherwise reopen its restricted right scan.
            reuse: if !step.full && repeated_key {
                InnerReuse::Materialize
            } else {
                InnerReuse::Scan
            },
            on_probes: vec![],
            predicates: Default::default(),
            parent_width: 0,
            lateral: false,
            output: if step.full {
                JoinOutput::PreserveLeft {
                    null_width: inner.slots.len(),
                }
            } else {
                JoinOutput::Matches
            },
            left_nulls: step.full.then(|| slots.iter().map(Vec::len).sum()),
        },
        method: if step.full {
            JoinMethod::ConstantFull { matches: true }
        } else {
            JoinMethod::NestedLoop { probe: None }
        },
    };
    let root = if let Some(gate) = gate {
        gate.wrap(root, RowLayout::new(prefix))
    } else {
        root
    };
    Ok((root, inner.slots, inner.origin))
}
pub(super) struct Gate<T, I> {
    pub(super) probes: Vec<physical_plan::ScalarProbe<T, I>>,
    pub(super) predicate: std::sync::Arc<physical_expr::PhysicalExpr>,
}

impl<T, I> Gate<T, I> {
    fn wrap(self, input: Node<T, I>, output: RowLayout) -> Node<T, I> {
        // The driving side produces a single zero-width row on success,
        // or no rows at all. Only success opens the guarded input.
        let values = Node::ScalarApply {
            outer: Box::new(Node::OneRow),
            probes: self.probes,
        };
        let test = Node::Filter {
            input: Box::new(values),
            predicates: physical_expr::ExpressionGroup::predicates(vec![self.predicate]),
        };
        let driver = Node::Projection {
            input: Box::new(test),
            expressions: physical_plan::Projection::Prefix(0),
        };
        Node::Join {
            outer: Box::new(driver),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: input,
                output,
            })),
            condition: JoinCondition {
                reuse: InnerReuse::Scan,
                on_probes: vec![],
                predicates: Default::default(),
                parent_width: 0,
                lateral: false,
                output: JoinOutput::Matches,
                left_nulls: None,
            },
            method: JoinMethod::NestedLoop { probe: None },
        }
    }
}
