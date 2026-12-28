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

//! Parameterize each UNION ALL arm with the other input of an inner join.
//! Keep the original column order at the output of the reversed loop.
use super::{Input, LogicalOperator, PlanCatalog};
use optimizer::physical_planner::join::Parameterized;
use physical_expr::InputSlot;
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnRef, Expr, Predicate};
use sql_types::{ColumnDesc, RowLayout};

pub(super) fn bind<C: PlanCatalog>(
    request: &Parameterized,
    root: &mut Node<C::Table, C::Index>,
    outer: &Input<C::Table, C::Index>,
    catalog: &C,
) -> Result<(), C::Error> {
    if !matches!(outer.source, Inner::Table(_)) {
        return Err(optimizer::Unsupported.into());
    }
    let Some(slot) = outer.slots.iter().position(|&id| id == request.outer_id) else {
        return Err(optimizer::Unsupported.into());
    };
    let children = match root {
        Node::Append { children } => &mut children[..],
        Node::Scan { .. } => std::slice::from_mut(root),
        _ => return Err(optimizer::Unsupported.into()),
    };
    if children.len() != request.arms.len() {
        return Err(optimizer::Unsupported.into());
    }
    let mut paths = Vec::new();
    for (node, &(index, position)) in children.iter_mut().zip(&request.arms) {
        let scan = match node {
            Node::Projection { input, .. } => &mut **input,
            other => other,
        };
        let Node::Scan { table, access } = scan else {
            return Err(optimizer::Unsupported.into());
        };
        if !matches!(
            access,
            ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
        ) {
            return Err(optimizer::Unsupported.into());
        }
        paths.push((access, (catalog.bind_index(table, index)?, position)));
    }
    // No partial rewrites when even one arm needs the original join.
    for (path, (index, position)) in paths {
        *path = ScanAccess::Secondary {
            index,
            key: IndexSearch::Outer {
                covered: false,
                slot: InputSlot(slot),
                position,
            },
        };
    }
    Ok(())
}

pub(super) fn reverse<T, I>(
    input: Node<T, I>,
    source: Inner<T, I>,
    output: Vec<ColumnDesc>,
    outer_width: usize,
    predicates: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
) -> Node<T, I> {
    let width = outer_width + output.len();
    let mut outer = super::outer_node(source);
    if !predicates.is_empty() {
        outer = Node::Filter {
            input: Box::new(outer),
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
        };
    }
    let join = Node::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: input,
            output: RowLayout::new(output),
        })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse: InnerReuse::Scan,
            on_probes: Vec::new(),
            predicates: Default::default(),
            output: JoinOutput::Matches,
            left_nulls: None,
            lateral: true,
            parent_width: 0,
        },
    };
    let items = (outer_width..width)
        .chain(0..outer_width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    }
}

/// A correlated arm can seek its own index before BindOuter prefixes
/// the row. Keep the original restriction to recheck every candidate.
pub(super) fn lateral_key<C: PlanCatalog>(
    catalog: &C,
    node: &LogicalOperator<'_>,
    filters: &[Predicate],
) -> Result<Option<u64>, C::Error> {
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = node
    else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled() || table.sampling.is_some() || table.index_hints.is_some() {
        return Ok(None);
    }
    let [
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        },
    ] = filters
    else {
        return Ok(None);
    };
    if optimizer::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return Ok(None);
    }
    let (column, parameter) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), expr @ Expr::OuterColumn { .. })
        | (expr @ Expr::OuterColumn { .. }, Expr::Column(ColumnRef::Column(v))) => (v, expr),
        _ => return Ok(None),
    };
    let ty = &column.column_type.sql_type;
    if !ty.is_signed_integer() || parameter.sql_type().is_none_or(|p| p.oid() != ty.oid()) {
        return Ok(None);
    }
    let Some(id) = column.catalog_id() else {
        return Ok(None);
    };
    let (Some(rows), Some(groups)) = (
        catalog.estimated_rows(table)?,
        catalog.estimated_groups(table, id.0)?,
    ) else {
        return Ok(None);
    };
    // Account for index descent and a random heap fetch per expected hit.
    let pages = (rows * (28. + catalog.estimated_payload(table)? as f32) / 8192.).ceil();
    Ok((4. * (1. + rows / groups.max(1.)) < pages + rows * 0.01).then_some(id.0))
}

pub(super) fn bind_lateral<C: PlanCatalog>(
    catalog: &C,
    id: u64,
    root: &mut Node<C::Table, C::Index>,
    parents: &[&[Vec<u64>]],
    slots: &[Vec<u64>],
    filters: &[Predicate],
) -> Result<(), C::Error> {
    let Node::Scan { table, access } = root else {
        return Ok(());
    };
    let width = parents
        .iter()
        .flat_map(|scope| scope.iter())
        .map(Vec::len)
        .sum();
    let Some((slot, _)) =
        super::PhysicalExprBuilder::correlated(parents, slots).integer_correlation(filters, width)
    else {
        return Ok(());
    };
    let Some(path) = catalog
        .covering_index(table, &[id], &[id])?
        .filter(|p| p.positions == [0])
    else {
        return Ok(());
    };
    *access = ScanAccess::Secondary {
        index: path.storage,
        key: IndexSearch::Outer {
            slot,
            position: 0,
            covered: false,
        },
    };
    Ok(())
}
