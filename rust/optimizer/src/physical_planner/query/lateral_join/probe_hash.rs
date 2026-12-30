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

//! A scalar index endpoint parameterized only by the hash build side
//! is constant across all matches of that row. Compute it once and
//! store it as an extra key, keeping both ON tests as rechecks.
use physical_plan::OperatorKind;
use super::super::{PhysicalExprBuilder, PlanCatalog};
use super::*;
use physical_plan::{IndexSearch, ProbeKind, ScanAccess, TupleSearch};
use query::{Comparison, Predicate};
use values::ScalarValue;

fn endpoint<T, I>(n: &mut Node<T, I>) -> Option<(&mut InputSlot, sql_types::SqlType)> {
    let Node { kind: OperatorKind::Projection { input, expressions }, .. } = n else {
        return None;
    };
    match expressions {
        Projection::Prefix(1) => (),
        Projection::Expressions {
            items,
            memo_slots: 0,
            ..
        } if matches!(items.as_slice(), [Item::Forward(InputSlot(0))]) => (),
        _ => return None,
    }
    let Node { kind: OperatorKind::ScalarSubquery { input, result_type, .. }, .. } = input.as_mut() else {
        return None;
    };
    let Node { kind: OperatorKind::Limit {
        input,
        offset: 0,
        count: 1,
    }, .. } = input.as_mut()
    else {
        return None;
    };
    let Node { kind: OperatorKind::Scan {
        access:
            ScanAccess::Secondary {
                key: IndexSearch::Endpoint(bounds),
                ..
            },
        ..
    }, .. } = input.as_mut()
    else {
        return None;
    };
    let (slot, _) = bounds.parameter.as_mut()?;
    Some((slot, result_type.clone()))
}

fn range(test: &PhysicalExpr, slots: &[u64]) -> Option<(u64, TupleSearch)> {
    let (comparison, key, value) = product::operands(test)?;
    if !matches!(
        comparison,
        Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge
    ) {
        return None;
    }
    let Kind::Constant(v) = value.kind() else {
        return None;
    };
    let value = v.as_i64().ok()??;
    Some((
        *slots.get(key.input_slot()?.0)?,
        TupleSearch {
            heap: None,
            bitmap: true,
            comparison,
            bound: vec![ScalarValue::bigint(value)],
        },
    ))
}

fn keys<T, I>(c: &JoinCondition<T, I>, left: usize, right: usize) -> Option<Vec<Keys>> {
    if c.output != JoinOutput::Matches
        || c.left_nulls.is_some()
        || c.parent_width != 0
        || c.lateral
        || c.predicates.len() < 2
    {
        return None;
    }
    let mut keys = vec![];
    for test in &c.predicates {
        let (Comparison::Eq, a, b) = product::operands(test)? else {
            return None;
        };
        let (a, b) = (a.input_slot()?, b.input_slot()?);
        let (l, r) = if a.0 < left { (a, b) } else { (b, a) };
        if l.0 >= left || r.0 > left + right {
            return None;
        }
        keys.push((l, InputSlot(r.0.checked_sub(left)?)));
    }
    keys.iter().any(|(_, r)| r.0 == right).then_some(keys)
}

pub(in super::super) fn apply<C: PlanCatalog>(
    catalog: &C,
    node: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    columns: &[catalog_types::Column],
    filters: &mut Vec<Predicate>,
) -> Result<(), C::Error> {
    let [a, b] = slots else { return Ok(()) };
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        condition,
        method,
    }, .. } = node
    else {
        return Ok(());
    };
    let ([filter], Inner::Table(rhs), JoinMethod::Hash { .. }) =
        (filters.as_slice(), &*inner, &*method)
    else {
        return Ok(());
    };
    if condition.on_probes.len() != 1 {
        return Ok(());
    }
    let Some(keys) = keys(condition, a.len(), b.len()) else {
        return Ok(());
    };
    let probe = &mut condition.on_probes[0];
    if probe.fixed_for_scan() || !matches!(probe.kind, ProbeKind::Scalar(_)) {
        return Ok(());
    }
    let Some((parameter, ty)) = endpoint(&mut probe.input) else {
        return Ok(());
    };
    if !(a.len()..a.len() + b.len()).contains(&parameter.0) {
        return Ok(());
    }
    let Node { kind: OperatorKind::Filter { input, predicates }, .. } = outer.as_mut() else {
        return Ok(());
    };
    if shape::full_scan(input).is_none() {
        return Ok(());
    }
    let ([test], Node { kind: OperatorKind::Scan { table: lhs, access }, .. }) = (predicates.as_slice(), input.as_mut())
    else {
        return Ok(());
    };
    let Some((l, lk)) = range(test, a) else {
        return Ok(());
    };
    if !matches!(filter, Predicate::Compare {
        left: query::Expr::Column(query::ColumnRef::Column(v)),
        right: query::Expr::SignedInteger { .. }, ..
    } if v.relation.0 == 1)
    {
        return Ok(());
    }
    let filter = PhysicalExprBuilder::join(vec![a, b]).predicate(filter)?;
    let Some(local) = remap(&filter, &|slot| slot.checked_sub(a.len())) else {
        return Ok(());
    };
    let Some((r, rk)) = range(&local, b) else {
        return Ok(());
    };
    let (Some(li), Some(ri)) = (
        catalog.bitmap_key(lhs, l, true)?,
        catalog.bitmap_key(rhs, r, true)?,
    ) else {
        return Ok(());
    };
    let mut output = Vec::new();
    for id in b {
        output.push(
            columns
                .iter()
                .find(|c| c.id == *id)
                .ok_or(Unsupported)?
                .column_type
                .clone(),
        );
    }
    output.push(sql_types::ColumnDesc::new(ty, true));
    parameter.0 -= a.len();
    *access = ScanAccess::Secondary {
        index: li,
        key: IndexSearch::Tuple(lk),
    };
    let Inner::Table(table) = std::mem::replace(
        inner,
        Inner::Query(Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::OneRow),
            output: RowLayout::new(output),
        })),
    ) else {
        unreachable!()
    };
    let scan = Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary {
            index: ri,
            key: IndexSearch::Tuple(rk),
        },
    });
    let build = Node::draft(OperatorKind::Filter {
        input: Box::new(scan),
        predicates: physical_expr::ExpressionGroup::predicates(vec![local]),
    });
    let applied = Node::draft(OperatorKind::ScalarApply {
        outer: Box::new(build),
        probes: std::mem::take(&mut condition.on_probes),
    });
    let Inner::Query(plan) = inner else {
        unreachable!()
    };
    plan.root = Node::draft(OperatorKind::Projection {
        input: Box::new(applied),
        expressions: Projection::from_items((0..=b.len()).map(|i| Item::Forward(InputSlot(i))).collect(), 0),
    });
    *method = JoinMethod::HashPairs {
        keys,
        build_left: false,
        widths: (a.len(), b.len() + 1),
    };
    filters.clear();
    Ok(())
}
