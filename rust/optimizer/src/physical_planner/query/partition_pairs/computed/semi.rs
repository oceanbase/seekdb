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

//! A strict, positive IN over a computed partition key can hash the
//! filtered RHS once per leaf. A NULL or a miss cannot pass WHERE.
use physical_plan::OperatorKind;
use super::super::super::Input;
use super::*;

pub(in super::super) fn build<C: PlanCatalog>(
    catalog: &C,
    left: &C::Table,
    slots: &[u64],
    fields: &[catalog_types::Column],
    inner: &Input<C::Table, C::Index>,
    conditions: &[Predicate],
    [lhs, rhs]: [&Expr; 2],
    filters: &[Predicate],
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    let Inner::Table(right) = &inner.source else {
        return Ok(None);
    };
    if !matches!(lhs, Expr::Column(ColumnRef::Column(_)))
        || lhs.sql_type() != rhs.sql_type()
        || local(lhs, 0).is_none()
        || local(rhs, 0).is_none()
        || !conditions
            .iter()
            .chain(filters)
            .all(|p| product::local_filter(p) == Some(0))
    {
        return Ok(None);
    }
    let leaves = catalog.expression_partitions([left, right], &[[lhs, rhs]])?;
    if leaves.is_empty() {
        return Ok(None);
    }
    let mut l = PhysicalExprBuilder::join(vec![slots]);
    let mut r = PhysicalExprBuilder::join(vec![&inner.slots]);
    let Some(key) = l.expression(lhs)?.input_slot() else {
        return Ok(None);
    };
    let expr = r.expression(rhs)?;
    let tests = filters
        .iter()
        .map(|p| l.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let rhs_tests = conditions
        .iter()
        .map(|p| r.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let merge_fields = if !catalog.join_methods().hash {
        let Some(v) = merge::fields(slots, fields) else {
            return Ok(None);
        };
        Some(v)
    } else {
        None
    };
    let mut columns = vec![];
    inner.append_columns(&mut columns)?;
    let n = columns.len();
    columns.push(ColumnDesc::new(expr.result_type().clone(), true));
    let ty = expr.result_type().clone();
    let qual = PhysicalExpr::try_new(
        physical_expr::PhysicalExprKind::NativeCompare(
            query::Comparison::Eq,
            None,
            PhysicalExpr::input(key, ty.clone()),
            PhysicalExpr::input(InputSlot(slots.len() + n), ty),
        ),
        sql_types::Oid::BOOL.sql_type(),
    )
    .map_err(|_| crate::Unsupported)?;
    let children = leaves
        .into_iter()
        .map(|[(a, _), (b, _)]| {
            let mut outer = outer_node(Inner::Table(a));
            if !tests.is_empty() {
                outer = Node::draft(OperatorKind::Filter {
                    input: Box::new(outer),
                    predicates: physical_expr::ExpressionGroup::predicates(tests.clone()),
                })
            }
            let inner = keyed(b, n, &expr, &rhs_tests);
            if let Some(fields) = merge_fields.as_ref() {
                return merge::join(
                    merge::sort(outer, fields, key),
                    merge::sort(inner, &columns, InputSlot(n)),
                    &columns,
                    (key, InputSlot(n)),
                    JoinOutput::Semi,
                );
            }
            Node::draft(OperatorKind::Join {
                outer: Box::new(outer),
                inner: Inner::Query(Box::new(PhysicalPlan {
                    root: inner,
                    output: RowLayout::new(columns.clone()),
                })),
                method: JoinMethod::Hash {
                    outer: vec![key],
                    inner: InputSlot(n),
                },
                condition: JoinCondition {
                    reuse: InnerReuse::Scan,
                    lateral: false,
                    left_nulls: None,
                    parent_width: 0,
                    predicates: physical_expr::ExpressionGroup::predicates(vec![qual.clone()]),
                    on_probes: vec![],
                    output: JoinOutput::Semi,
                },
            })
        })
        .collect();
    Ok(Some(Node::draft(OperatorKind::Append { children })))
}
