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

//! Put a base scan outside a small VALUES driver when a lateral membership
//! test needs both. The dependent subtree must still see its parameters in
//! the original order, including hidden columns of the base relation.
use super::super::{LogicalPlan, PlanCatalog};
use super::*;
use physical_plan::ProbeKind;
use sql_types::ColumnDesc;

pub(in super::super) struct Request {
    values: Vec<ColumnDesc>,
    width: usize,
}

pub(in super::super) fn request<C: PlanCatalog>(
    catalog: &C,
    outer: &Inner<C::Table, C::Index>,
    right: &LogicalPlan<'_>,
) -> Option<Request> {
    let Inner::Query(plan) = outer else {
        return None;
    };
    let Node::Values { rows } = &plan.root else {
        return None;
    };
    if rows.len() < 2
        || !rows.iter().flatten().all(|e| match e.kind() {
            Kind::Constant(_) => true,
            Kind::AssignSqlValue { input, .. } => matches!(input.kind(), Kind::Constant(_)),
            _ => false,
        })
    {
        return None;
    }
    let LogicalPlan::Inline {
        input,
        lateral: true,
        ..
    } = right
    else {
        return None;
    };
    let LogicalPlan::Project { input, .. } = input.as_ref() else {
        return None;
    };
    let LogicalPlan::Filter { input, .. } = input.as_ref() else {
        return None;
    };
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = input.as_ref()
    else {
        return None;
    };
    if !matches!(**right, LogicalPlan::Inline { lateral: true, .. })
        || !conditions.is_empty()
        || !on_probes.is_empty()
    {
        return None;
    }
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = left.as_ref()
    else {
        return None;
    };
    if table.sampling.is_some() {
        return None;
    }
    Some(Request {
        values: plan.output.columns().to_vec(),
        width: catalog.scan_width(table)?,
    })
}

fn membership<T, I>(mut input: &Node<T, I>) -> bool {
    loop {
        input = match input {
            Node::Projection { input, .. }
            | Node::BindOuter { input }
            | Node::Filter { input, .. } => input,
            Node::ScalarApply { probes, .. } => {
                return matches!(probes.as_slice(),[p] if matches!(p.kind,ProbeKind::RowTest{..}))
            }
            _ => return false,
        }
    }
}

fn cross<T, I>(c: &JoinCondition<T, I>, parent: usize) -> bool {
    c.lateral
        && c.parent_width == parent
        && c.predicates.is_empty()
        && c.on_probes.is_empty()
        && c.output == JoinOutput::Matches
        && c.left_nulls.is_none()
        && c.reuse == InnerReuse::Scan
}

fn forward(i: usize) -> Item {
    Item::Forward(InputSlot(i))
}

fn project<T, I>(node: Node<T, I>, items: Vec<Item>) -> Node<T, I> {
    Node::Projection {
        input: Box::new(node),
        expressions: Projection::from_items(items, 0),
    }
}

impl Request {
    pub(in super::super) fn apply<T, I>(self, root: &mut Node<T, I>) -> Option<()> {
        let count = self.values.len();
        let width = self.width;
        let Node::Join {
            outer,
            inner: Inner::Query(sub),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = root
        else {
            return None;
        };
        if !cross(condition, 0) || !matches!(**outer, Node::Values { .. }) {
            return None;
        }
        let Node::Projection {
            input,
            expressions:
                Projection::Expressions {
                    items,
                    memo_slots: 0,
                    ..
                },
        } = &sub.root
        else {
            return None;
        };
        let Node::Filter { input, predicates } = input.as_ref() else {
            return None;
        };
        if predicates.is_empty() || !predicates.iter().all(|p| product::operands(p).is_some()) {
            return None;
        }
        let Node::BindOuter { input } = input.as_ref() else {
            return None;
        };
        let Node::Join {
            outer: scan,
            inner: Inner::Query(probe),
            condition: c,
            method: JoinMethod::NestedLoop { probe: None },
        } = input.as_ref()
        else {
            return None;
        };
        if !cross(c, count)
            || !membership(&probe.root)
            || !matches!(**scan, Node::Scan { .. })
            || items.len() != sub.output.len()
        {
            return None;
        }
        // Move the qualification to the forwarding subquery boundary.
        // Leave the paginated membership input intact below this point.
        let Node::Projection {
            input,
            expressions:
                Projection::Expressions {
                    items: fields,
                    memo_slots: 0,
                    ..
                },
        } = &probe.root
        else {
            return None;
        };
        if !matches!(**input, Node::BindOuter { .. })
            || !fields.iter().all(|i| matches!(i, Item::Forward(_)))
        {
            return None;
        }
        let base = count + width;
        let checks = predicates
            .iter()
            .map(|p| {
                remap(p, &|i| {
                    if i < base {
                        return Some(i);
                    }
                    match fields.get(i - base)? {
                        Item::Forward(s) => Some(s.0),
                        _ => None,
                    }
                })
            })
            .collect::<Option<Vec<_>>>()?;
        // Only forward the dependent columns from the second loop. Read
        // driver fields directly from the new outer scan.
        let mut columns = self.values;
        let mut nested = (0..count).map(forward).collect::<Vec<_>>();
        let mut result = (width..width + count).map(forward).collect::<Vec<_>>();
        for (item, col) in items.iter().zip(sub.output.columns()) {
            let Item::Forward(slot) = item else {
                return None;
            };
            if (count..count + width).contains(&slot.0) {
                result.push(forward(slot.0 - count));
            } else {
                result.push(forward(width + columns.len()));
                columns.push(col.clone());
                nested.push(Item::Forward(*slot));
            }
        }
        let Node::Join {
            outer: values,
            inner: Inner::Query(sub),
            method,
            condition,
        } = std::mem::replace(root, Node::OneRow)
        else {
            unreachable!()
        };
        let Node::Projection { input, .. } = sub.root else {
            unreachable!()
        };
        let Node::Filter { input, .. } = *input else {
            unreachable!()
        };
        let Node::BindOuter { input } = *input else {
            unreachable!()
        };
        let Node::Join {
            outer,
            mut inner,
            condition: mut local,
            method: strategy,
        } = *input
        else {
            unreachable!()
        };
        let Inner::Query(probe) = &mut inner else {
            unreachable!()
        };
        let Node::Projection { input, .. } = &mut probe.root else {
            unreachable!()
        };
        let child = std::mem::replace(input, Box::new(Node::OneRow));
        **input = Node::Filter {
            input: child,
            predicates: physical_plan::ExpressionGroup::predicates(checks),
        };
        local.parent_width = 0;
        let bound = project(
            Node::BindOuter { input: values },
            (width..width + count)
                .chain(0..width)
                .map(forward)
                .collect(),
        );
        let join = Node::Join {
            outer: Box::new(bound),
            inner,
            condition: local,
            method: strategy,
        };
        let branch = project(join, nested);
        let plan = PhysicalPlan {
            root: branch,
            output: RowLayout::new(columns),
        };
        *root = project(
            Node::Join {
                outer,
                inner: Inner::Query(Box::new(plan)),
                condition,
                method,
            },
            result,
        );
        Some(())
    }
}
