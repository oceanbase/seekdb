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

//! Drive a covering tuple lookup from independent, one-row aggregates.
//! A key can depend on both results. Their mutual equality is still a
//! join filter, even when an equivalent term is also an index bound.
use physical_plan::OperatorKind;
use super::super::{LogicalPlan, PhysicalExprBuilder, PlanCatalog, ProjectionSpec};
use super::*;
use physical_plan::{IndexSearch, ScanAccess};
use query::{ColumnRef, Comparison, Expr, JoinKind};
use sql_types::ColumnDesc;

pub(in super::super) fn candidate(node: &LogicalPlan<'_>, spec: &ProjectionSpec<'_>) -> bool {
    if !spec.order.is_empty()
        || spec.distinct
        || !spec.group_keys.is_empty()
        || spec.filter.len() < 3
        || !spec.filter.iter().all(query::Predicate::is_immutable)
        || !spec
            .projection
            .iter()
            .all(|t| matches!(&t.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return false;
    }
    let mut current = node;
    for _ in 0..2 {
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Inner,
            lock: None,
            conditions,
            on_probes,
        } = current
        else {
            return false;
        };
        if !conditions.is_empty()
            || !on_probes.is_empty()
            || !matches!(right.as_ref(), LogicalPlan::Inline { lateral: false, .. })
        {
            return false;
        }
        current = left;
    }
    shape::logical_scan(current).is_some()
}

fn scalar<T, I>(mut n: &Node<T, I>) -> bool {
    while let Node { kind: OperatorKind::Projection { input, expressions }, .. } = n {
        if let Projection::Expressions { items, .. } = expressions {
            if items
                .iter()
                .any(|item| matches!(item,Item::Compute{expr,..} if !dependent::simple(expr)))
            {
                return false;
            }
        }
        n = input;
    }
    let Node { kind: OperatorKind::Aggregate {
        input,
        keys,
        expressions,
        ..
    }, .. } = n
    else {
        return false;
    };
    if !keys.is_empty()
        || !matches!(
            expressions.as_slice(),
            [physical_plan::AggregateExpr::Call(_)]
        )
    {
        return false;
    }
    let mut scan = input.as_ref();
    while let Node { kind: OperatorKind::Projection { input, expressions }, .. } = scan {
        if matches!(expressions,Projection::Expressions{items,..} if items.iter().any(|i| !matches!(i,Item::Forward(_))))
        {
            return false;
        }
        scan = input;
    }
    shape::full_scan(scan).is_some()
}

fn parts<T, I>(node: &Node<T, I>) -> Option<&Node<T, I>> {
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
    }, .. } = node
    else {
        return None;
    };
    (c.output == JoinOutput::Matches
        && !c.lateral
        && c.on_probes.is_empty()
        && c.predicates.is_empty()
        && c.parent_width == 0
        && c.left_nulls.is_none()
        && scalar(&plan.root))
    .then_some(outer.as_ref())
}

struct Lookup {
    ids: Vec<u64>,
    keys: Vec<Arc<PhysicalExpr>>,
    checks: Vec<Arc<PhysicalExpr>>,
}
impl Lookup {
    fn bind(spec: &ProjectionSpec<'_>, slots: &[Vec<u64>]) -> Option<Self> {
        let [table, first, second] = slots else {
            return None;
        };
        if first.len() != 1 || second.len() != 1 {
            return None;
        }
        let width = table.len();
        let mut bindings = PhysicalExprBuilder::join(vec![table, first, second]);
        let local = |slot: usize| slot.checked_sub(width).filter(|i| *i < 2);
        let mut path = Self {
            ids: vec![],
            keys: vec![],
            checks: vec![],
        };
        for test in &spec.filter {
            let expr = bindings.predicate(test).ok()?;
            let (Comparison::Eq, a, b) = product::operands(&expr)? else {
                return None;
            };
            if !dependent::simple(&expr) {
                return None;
            }
            let field = |e: &PhysicalExpr| table.get(e.input_slot()?.0).copied();
            let (id, value) = match (field(a), field(b)) {
                (Some(id), None) => (id, b),
                (None, Some(id)) => (id, a),
                (None, None) => {
                    let (a, b) = (local(a.input_slot()?.0)?, local(b.input_slot()?.0)?);
                    if a == b {
                        return None;
                    }
                    path.checks.push(remap(&expr, &local)?);
                    continue;
                }
                _ => return None,
            };
            if path.ids.contains(&id) {
                return None;
            }
            path.ids.push(id);
            path.keys.push(remap(value, &local)?);
        }
        if path.checks.is_empty() || path.keys.len() < 2 || !bindings.parameter_types().is_empty() {
            return None;
        }
        for target in &spec.projection {
            let Expr::Column(ColumnRef::Column(v)) = &target.expression else {
                return None;
            };
            if v.relation.0 == 0 && !path.ids.contains(&v.catalog_id()?.0) {
                return None;
            }
        }
        Some(path)
    }
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    mut columns: Vec<ColumnDesc>,
    spec: &mut ProjectionSpec<'_>,
) -> Result<(), C::Error> {
    let Some(scan) = parts(node).and_then(parts) else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = scan else {
        return Ok(());
    };
    let Some(path) = Lookup::bind(spec, slots) else {
        return Ok(());
    };
    let n = slots[0].len();
    if shape::full_scan(scan).is_none() || columns.len() != n + 2 {
        return Ok(());
    }
    let Some(idx) = catalog
        .covering_index(table, &path.ids, &path.ids)?
        .filter(|p| !p.fetch_heap && p.positions.len() == path.ids.len())
    else {
        return Ok(());
    };
    let mut driver = columns.split_off(n);
    let mut items = vec![Item::Forward(InputSlot(0)), Item::Forward(InputSlot(1))];
    let mut keys = vec![];
    for &i in &idx.positions {
        let expr = path.keys.get(i).ok_or(Unsupported)?.clone();
        if let Some(slot) = expr.input_slot() {
            keys.push(slot);
        } else {
            let result_type = expr.result_type().clone();
            keys.push(InputSlot(items.len()));
            driver.push(ColumnDesc::new(result_type.clone(), true));
            items.push(Item::Compute { expr, result_type });
        }
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(second),
        ..
    }, .. } = std::mem::replace(node, Node::draft(OperatorKind::OneRow))
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(first),
        ..
    }, .. } = *outer
    else {
        unreachable!()
    };
    let Node { kind: OperatorKind::Scan { table, .. }, .. } = *outer else {
        unreachable!()
    };
    let bound = Node::draft(OperatorKind::Projection {
        input: Box::new(Node::draft(OperatorKind::BindOuter {
            input: Box::new(second.root),
        })),
        expressions: Projection::from_items(items, 0),
    });
    let index = Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary {
            index: idx.storage,
            key: IndexSearch::OuterTuple {
                slots: keys,
                covered: true,
            },
        },
    });
    let start = 1 + driver.len();
    driver.extend_from_slice(&columns);
    let mut lookup = seek::dependent(bound, index, columns);
    let Node { kind: OperatorKind::Join { condition, .. }, .. } = &mut lookup else {
        unreachable!()
    };
    condition.predicates = physical_expr::ExpressionGroup::predicates(path.checks);
    let result = seek::dependent(first.root, lookup, driver);
    // Drop the duplicate parent prefix and the temporary key expressions.
    let items = (start..start + n)
        .chain([0, 2])
        .map(|i| Item::Forward(InputSlot(i)))
        .collect();
    *node = Node::draft(OperatorKind::Projection {
        input: Box::new(result),
        expressions: Projection::from_items(items, 0),
    });
    spec.filter.clear();
    Ok(())
}
