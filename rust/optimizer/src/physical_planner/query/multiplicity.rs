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

//! When a parent consumes only the cardinality of an inner join, repeated
//! build keys need a count rather than a copy of each matching heap row.
use physical_plan::OperatorKind;
use super::{access, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported};
use physical_plan::{
    Inner, JoinMethod, JoinOutput, Operator as Node, PhysicalPlan, Projection, ProjectionItem,
};
use query::{ColumnRef, Expr, RelationIndex};
use sql_types::RowLayout;

fn local(expr: &Expr) -> bool {
    match expr {
        Expr::Column(ColumnRef::Column(v)) => v.relation.0 == 1,
        Expr::Column(_)
        | Expr::OuterColumn { .. }
        | Expr::Subquery { .. }
        | Expr::OutputRef { .. } => false,
        _ => !expr.any_child(|c| !local(c)),
    }
}

/// Repeated index probes would fetch every duplicate before testing
/// an inner-local filter. Count the qualified build keys in one pass.
pub(super) fn filtered_count(spec: &ProjectionSpec<'_>, node: &super::LogicalPlan<'_>) -> bool {
    use super::LogicalPlan;
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return false;
    };
    if !conditions.is_empty()
        || !on_probes.is_empty()
        || spec.filter.len() < 2
        || ![left, right]
            .iter()
            .all(|p| matches!(&***p, LogicalPlan::Scan { lock: None, .. }))
        || !cardinality_only(spec)
    {
        return false;
    }
    let mut equality = false;
    for p in &spec.filter {
        if let Some((v, _)) = access::join_equality(p, RelationIndex(1)) {
            if equality || v.relation.0 != 0 || !v.column_type.sql_type.is_signed_integer() {
                return false;
            }
            equality = true;
        } else if p.uses_parameter() || !p.is_immutable() || p.any_child(|e| !local(e)) {
            return false;
        }
    }
    equality
}

// A USING or ON equality is already bound to the concatenated row. Only
// remove the exact hash condition, with no residual test or payload.
fn counted_equality(
    predicate: &physical_expr::PhysicalExpr, probe: usize, key: usize,
) -> Option<sql_types::ColumnDesc> {
    use physical_expr::PhysicalExprKind as Kind;
    let (left, right) = match predicate.kind() {
        Kind::Call { function, arguments, volatility, .. }
            if *volatility == sql_types::postgres::routines::Volatility::Immutable
                && function.oid().0 < sql_types::Oid::FIRST_USER.0
                && function.is_strict() && function.comparison() == Some(query::Comparison::Eq) => {
            let [left, right] = arguments.as_ref() else { return None };
            (left, right)
        }
        Kind::NativeCompare(query::Comparison::Eq, _, left, right) => (left, right),
        _ => return None,
    };
    let (left, right) = if left.input_slot()?.0 == probe { (left, right) } else { (right, left) };
    if left.input_slot()?.0 != probe || right.input_slot()?.0 != key
        || !left.result_type().is_signed_integer() || !right.result_type().is_signed_integer() {
        return None;
    }
    Some(sql_types::ColumnDesc::new(right.result_type().clone(), true))
}

pub(super) fn compact<C: PlanCatalog>(
    catalog: &C,
    root: &mut Node<C::Table, C::Index>,
    slots: &[Vec<u64>],
    spec: &mut ProjectionSpec<'_>,
) -> Result<(), C::Error> {
    let [lhs, rhs] = slots else { return Ok(()) };
    if !cardinality_only(spec) {
        return Ok(());
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner,
        method,
        condition,
    }, .. } = root
    else {
        return Ok(());
    };
    if condition.output != JoinOutput::Matches
        || condition.left_nulls.is_some()
        || condition.lateral
        || !condition.on_probes.is_empty()
        || condition.parent_width != 0
    {
        return Ok(());
    }
    let JoinMethod::Hash {
        outer: keys,
        inner: build,
    } = method
    else {
        return Ok(());
    };
    let [probe] = keys.as_slice() else {
        return Ok(());
    };
    let Node { kind: OperatorKind::Scan {
        table,
        access: path,
    }, .. } = outer.as_mut()
    else {
        return Ok(());
    };
    let Inner::Table(build_table) = inner else { return Ok(()) };
    let mut equality = match condition.predicates.as_slice() {
        [] => None,
        [test] if spec.filter.is_empty() => {
            let Some(column) = counted_equality(test, probe.0, lhs.len() + build.0) else { return Ok(()) };
            if catalog.parallel_scan(table, false, true, 1)?.is_none()
                || catalog.parallel_scan(build_table, false, true, 1)?.is_none() {
                return Ok(());
            }
            Some((None, column))
        }
        _ => return Ok(()),
    };
    for (i, p) in spec.filter.iter().enumerate() {
        if let Some((v, id)) = access::join_equality(p, RelationIndex(1)) {
            if v.relation.0 != 0
                || v.catalog_id().map(|k| k.0) != lhs.get(probe.0).copied()
                || rhs.get(build.0) != Some(&id)
                || !v.column_type.sql_type.is_signed_integer()
                || equality.replace((Some(i), v.column_type)).is_some()
            {
                return Ok(());
            }
        } else if p.uses_parameter() || !p.is_immutable() || p.any_child(|e| !local(e)) {
            return Ok(());
        }
    }
    let Some((index, mut column)) = equality else {
        return Ok(());
    };
    let key = *lhs.get(probe.0).ok_or(Unsupported)?;
    if index.is_some() && catalog.index_scans_enabled() {
        if let Some(cover) = catalog
            .covering_index(table, &[key], &[key])?
            .filter(|c| !c.fetch_heap && c.positions == [0])
        {
            *path = super::merge_group::scan(cover);
        }
    }
    let mut bindings = PhysicalExprBuilder::join(vec![&[], rhs]);
    if let Some(index) = index {
        spec.filter.remove(index);
    } else {
        condition.predicates = physical_expr::ExpressionGroup::predicates(Vec::new());
    }
    let predicates = spec
        .filter
        .drain(..)
        .map(|p| bindings.predicate(&p))
        .collect::<Result<Vec<_>, _>>()?;
    column.nullable = true;
    let output = RowLayout::new(vec![column]);
    let old = std::mem::replace(
        inner,
        Inner::Query(Box::new(PhysicalPlan {
            root: Node::draft(OperatorKind::OneRow),
            output,
        })),
    );
    let mut child = super::outer_node(old);
    if !predicates.is_empty() {
        child = Node::draft(OperatorKind::Filter {
            input: Box::new(child),
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
        });
    }
    let Inner::Query(plan) = inner else {
        return Err(Unsupported.into());
    };
    plan.root = Node::draft(OperatorKind::Projection {
        input: Box::new(child),
        expressions: Projection::from_items(vec![ProjectionItem::Forward(*build)], 0),
    });
    *method = JoinMethod::CountedHash { probe: *probe };
    Ok(())
}

pub(super) fn cardinality_only(spec: &ProjectionSpec<'_>) -> bool {
    spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && spec.order.is_empty()
        && !spec.projection.is_empty()
        && spec.projection.iter().all(|t| {
            matches!(&t.expression,Expr::Aggregate(a)
        if a.arguments.is_empty() && a.filter.is_none() && a.order.is_empty() && !a.distinct)
        })
}
