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

//! Prove complete parameter sets before reusing lateral scan results.
use super::*;
use query::{ColumnRef, Expr};

#[derive(Default)]
struct Parameter(Option<u64>);

impl Parameter {
    fn accepts(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(var),
            } if var.relation.0 == 0 && var.column_type.sql_type.is_signed_integer() => {
                let Some(id) = var.catalog_id() else {
                    return false;
                };
                *self.0.get_or_insert(id.0) == id.0
            }
            Expr::OuterColumn { .. } | Expr::OuterOutput { .. } | Expr::Subquery { .. } => false,
            _ => !expr.any_child(|child| !self.accepts(child)),
        }
    }

    fn visit(&mut self, plan: &LogicalPlan<'_>, in_cte: bool) -> bool {
        match plan {
            LogicalPlan::Project { columns, input, .. } => {
                columns
                    .iter()
                    .all(|t| (in_cte || t.expression.is_immutable()) && self.accepts(&t.expression))
                    && self.visit(input, in_cte)
            }
            LogicalPlan::Filter { predicates, input } => {
                predicates.iter().all(|p| {
                    (in_cte || p.is_immutable()) && !p.any_child(|expr| !self.accepts(expr))
                }) && self.visit(input, in_cte)
            }
            LogicalPlan::Inline {
                lateral: false,
                input,
                ..
            } if !in_cte => {
                self.visit(input, true) && matches!(**input, LogicalPlan::Recursive { .. })
            }
            // The CTE is materialized once per parameter. Its own volatile
            // expressions run when populating it, unlike a volatile target
            // of the parent lateral subquery which runs for every left row.
            LogicalPlan::Recursive {
                anchor,
                filter,
                projection,
                ..
            } if in_cte => {
                projection.iter().all(|t| self.accepts(&t.expression))
                    && filter
                        .iter()
                        .all(|p| !p.any_child(|expr| !self.accepts(expr)))
                    && self.visit(anchor, true)
            }
            LogicalPlan::OneRow => in_cte,
            _ => false,
        }
    }
}

pub(super) fn choose<C: PlanCatalog>(
    plan: &LogicalPlan<'_>,
    table: &RelationRef<'_>,
    catalog: &C,
) -> Result<Option<u64>, C::Error> {
    let mut key = Parameter::default();
    if !key.visit(plan, false) {
        return Ok(None);
    }
    let Some(column) = key.0 else { return Ok(None) };
    Ok(
        match (
            catalog.estimated_rows(table)?,
            catalog.estimated_groups(table, column)?,
        ) {
            (Some(rows), Some(groups)) if groups > 0.0 && groups < rows => Some(column),
            _ => None,
        },
    )
}

/// A constant append contains a bounded set of keys that repeats for every
/// row on its left. Only reuse a correlated scan when its entire result is
/// a forwarded key, optionally falling back to a local scan column.
pub(super) fn forwarded<T, I>(
    outer: &PhysicalNode<T, I>,
    inner: &executor::plan::Inner<T, I>,
    width: usize,
    previous: &[u64],
) -> Option<executor::plan::InnerReuse> {
    use executor::plan::{
        Inner, InnerReuse, PhysicalNode as Node, PrimaryKeySelection, PrimaryScan, Projection,
        ProjectionItem, ScanAccess,
    };
    let Node::Join {
        inner: source,
        condition,
        ..
    } = outer
    else {
        return None;
    };
    if !constant_append(source) || condition.lateral || condition.reuse != InnerReuse::Materialize {
        return None;
    }
    let Inner::Query(plan) = inner else {
        return None;
    };
    let [output] = plan.output.columns() else {
        return None;
    };
    if !output.sql_type.is_signed_integer() {
        return None;
    }
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = &plan.root
    else {
        return None;
    };
    let slot = match items.as_slice() {
        [ProjectionItem::Forward(slot)] => *slot,
        [ProjectionItem::Compute { expr, .. }] => {
            // A local fallback can vary per inner row without adding an
            // outer dependency. Check both physical slots before caching.
            let scalar::PhysicalExprKind::FirstNonNull { inputs, .. } = expr.kind() else {
                return None;
            };
            let [key, fallback] = inputs.as_slice() else {
                return None;
            };
            if fallback.input_slot()?.0 < width || !key.result_type().is_signed_integer() {
                return None;
            }
            key.input_slot()?
        }
        _ => return None,
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    if !matches!(
        &**input,
        Node::Scan {
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            ..
        }
    ) {
        return None;
    }
    let column = *previous.get(slot.0.checked_sub(width.checked_sub(previous.len())?)?)?;
    Some(InnerReuse::Memoize { slot, column })
}

pub(super) fn constant_append<T, I>(input: &executor::plan::Inner<T, I>) -> bool {
    use executor::plan::{Inner, PhysicalNode as Node, Projection, ProjectionItem};
    use scalar::PhysicalExprKind as Kind;
    let Inner::Query(plan) = input else {
        return false;
    };
    let Node::Append { children } = &plan.root else {
        return false;
    };
    children.iter().all(|arm| {
        let Node::Projection { input, expressions:Projection::Expressions{items,..} } = arm else { return false; };
        matches!(**input,Node::OneRow) && items.iter().all(|item|match item {
            ProjectionItem::Constant(_) => true,
            ProjectionItem::Compute{expr,..} => matches!(expr.kind(), Kind::Convert{input} if matches!(input.kind(),Kind::Constant(_))),
            _ => false,
        })
    })
}

/// A bounded projection over a plain scan can depend on its caller only
/// through the forwarded outer slots. Exclude computed expressions and
/// restricted scans, which could have other parameters or side effects.
pub(super) fn limited<T, I>(
    inner: &executor::plan::Inner<T, I>,
    width: usize,
) -> Option<executor::plan::InnerReuse> {
    use executor::plan::{
        Inner, InnerReuse, PhysicalNode as Node, PrimaryKeySelection, PrimaryScan, Projection,
        ProjectionItem, ScanAccess,
    };
    let Inner::Query(plan) = inner else {
        return None;
    };
    let Node::Limit { input, count: 1, .. } = &plan.root else {
        return None;
    };
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = input.as_ref() else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    if !matches!(
        &**input,
        Node::Scan {
            access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            ..
        }
    ) || items.len() != plan.output.columns().len() {
        return None;
    }
    let mut keys = [None; 2];
    for (item, column) in items.iter().zip(plan.output.columns()) {
        let ProjectionItem::Forward(slot) = item else { return None };
        if slot.0 >= width || keys.contains(&Some(*slot)) {
            continue;
        }
        let ty = &column.sql_type;
        if !ty.is_signed_integer() && ty.builtin() != Some(sql_types::Oid::TEXT) {
            return None;
        }
        *keys.iter_mut().find(|key| key.is_none())? = Some(*slot);
    }
    Some(InnerReuse::MemoizeBinary { first: keys[0]?, second: keys[1] })
}
