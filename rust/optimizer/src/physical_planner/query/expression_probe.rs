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

//! Project a right-side key once per row and use it to probe an indexed
//! left input. Only the probe sees the extra slot and reversed row order.
use physical_plan::OperatorKind;
use super::{access, outer_node, PlanBuildError, PlanCatalog};
use crate::physical_planner::join::placement::references_prefix;
use physical_plan::{
    IndexNestedLoopJoin, IndexProbe, Inner, InnerReuse, JoinCondition, JoinOutput,
    Operator as Node, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem as Item,
    ScalarProbe, ScanAccess,
};
use query::{ColumnRef, Comparison, Expr, Predicate};
use physical_expr::{InputSlot, PhysicalExpr, PhysicalExprKind};
use sql_types::Oid;
use std::sync::Arc;

pub(super) struct Path<'a, I> {
    pub expression: &'a Expr,
    slot: usize,
    index: I,
}

// Subqueries are lazy, invocation-local constants only after checking
// their bindings. A quantified row test can still read the other side.
fn independent(probe: &crate::ScalarProbe<'_>) -> bool {
    let crate::ScalarProbe::Rows(row) = probe else {
        return false;
    };
    row.independent
        && row.children.is_empty()
        && row.target.expression.is_immutable()
        && row.predicates.iter().all(Predicate::is_immutable)
        && row.order.iter().all(|key| key.expression.is_immutable())
        && matches!(
            row.input,
            crate::LogicalPlan::OneRow | crate::LogicalPlan::Scan { lock: None, .. }
        )
}

fn reusable(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery { width: 1, .. } => return true,
        Expr::Call { function, .. } if function.is_immutable() => (),
        Expr::Case(case) if case.comparisons.iter().all(|c| c.is_immutable()) => (),
        Expr::Predicate(test) if matches!(&**test, Predicate::Truth(_)) => (),
        Expr::Coalesce { .. } => (),
        _ => return expr.is_immutable(),
    }
    !expr.any_child(|child| !reusable(child))
}

pub(super) fn choose<'a, C: PlanCatalog>(
    catalog: &mut C,
    root: &Node<C::Table, C::Index>,
    slots: &[u64],
    inner: &Inner<C::Table, C::Index>,
    conditions: &'a [Predicate],
    probes: &[(usize, crate::ScalarProbe<'_>)],
) -> Result<Option<Path<'a, C::Index>>, C::Error> {
    let Node { kind: OperatorKind::Scan {
        table,
        access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
    }, .. } = root
    else {
        return Ok(None);
    };
    let [Predicate::Compare {
        operator,
        left,
        right,
        ..
    }] = conditions
    else {
        return Ok(None);
    };
    let (column, expression) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), expr) | (expr, Expr::Column(ColumnRef::Column(v)))
            if v.relation.0 == 0 =>
        {
            (v, expr)
        }
        _ => return Ok(None),
    };
    let ty = &column.column_type.sql_type;
    if !matches!(inner, Inner::Table(_))
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !matches!(ty.builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
        || expression.try_return_type() != Some(ty)
        || matches!(expression, Expr::Column(_))
        || !expression.depends_on_row()
        || references_prefix(expression, 1)
        || expression.contains_set_returning_call()
        || !probes.iter().all(|(_, probe)| independent(probe))
        || !reusable(expression)
    {
        return Ok(None);
    }
    let Some(id) = column.catalog_id() else {
        return Ok(None);
    };
    let Some(slot) = slots.iter().position(|&n| n == id.0) else {
        return Ok(None);
    };
    Ok(catalog
        .index(table, |_| true, |key, _| (key == id.0).then_some(()))?
        .map(|(index, ())| Path {
            expression,
            slot,
            index,
        }))
}

impl<I> Path<'_, I> {
    pub(super) fn build<T>(
        self,
        left: Node<T, I>,
        right: Inner<T, I>,
        (left_width, right_width): (usize, usize),
        prefix: usize,
        key: Arc<PhysicalExpr>,
        probes: Vec<ScalarProbe<T, I>>,
    ) -> Result<Node<T, I>, PlanBuildError> {
        let Node { kind: OperatorKind::Scan { table, .. }, .. } = left else {
            return Err(PlanBuildError::Unsupported);
        };
        let mut driver = outer_node(right);
        if prefix != 0 {
            driver = Node::draft(OperatorKind::BindOuter {
                input: Box::new(driver),
            });
        }
        if !probes.is_empty() {
            driver = Node::draft(OperatorKind::ScalarApply {
                outer: Box::new(driver),
                probes,
            });
        }
        // Keep the whole expression above ScalarApply, so CASE and COALESCE
        // request only the subplans selected for this particular row.
        let forward = |i| Item::Forward(InputSlot(i));
        let mut items: Vec<_> = (prefix..prefix + right_width).map(forward).collect();
        let result_type = key.result_type().clone();
        items.push(Item::Compute {
            expr: key,
            result_type: result_type.clone(),
        });
        driver = Node::draft(OperatorKind::Projection {
            input: Box::new(driver),
            expressions: Projection::from_items(items, 0),
        });

        // Secondary indexes yield candidates. Recheck equality with the
        // projected key, without rerunning the expression on duplicates.
        let outer_slot = InputSlot(right_width);
        let base = right_width + 1;
        let test = PhysicalExpr::try_new(
            PhysicalExprKind::NativeCompare(
                Comparison::Eq,
                None,
                PhysicalExpr::input(InputSlot(base + self.slot), result_type.clone()),
                PhysicalExpr::input(outer_slot, result_type),
            ),
            Oid::BOOL.sql_type(),
        )?;
        let join = Node::draft(OperatorKind::IndexNestedLoopJoin(IndexNestedLoopJoin {
            outer: Box::new(driver),
            inner: IndexProbe {
                table,
                index: self.index,
            },
            outer_slot,
            suffix: None,
            condition: JoinCondition {
                reuse: InnerReuse::CheckNonEmpty,
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
                output: JoinOutput::Matches,
                left_nulls: None,
            },
        }));
        let items = (base..base + left_width)
            .chain(0..right_width)
            .map(forward)
            .collect();
        Ok(Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(items, 0),
        }))
    }
}
