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

//! Probe a base scan or each UNION ALL arm with the other input of an inner join.
//! Keep the original column order at the output of the reversed loop.
use physical_plan::OperatorKind;
use super::{Input, LogicalPlan, PlanCatalog};
use physical_expr::InputSlot;
use physical_plan::{
    IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, SetBranchExecution};
use sql_types::{query::SetOperator, ColumnDesc, RowLayout};

pub(super) struct Request {
    outer_id: u64,
    memoize: bool,
    keys: Vec<Expr>,
    pub(super) filters: Vec<Predicate>,
}

pub(super) fn request(node: &LogicalPlan<'_>, first_row: bool, reverse: bool) -> Option<Request> {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    // A first-row probe can reverse a filtered inner join whether its
    // driver restriction is still in ON or already attached to the scan.
    let (right, local) = match right.as_ref() {
        LogicalPlan::Filter { input, predicates } if first_row => (input.as_ref(), predicates.as_slice()),
        scan => (scan, &[][..]),
    };
    super::shape::logical_scan(right)?;
    if !on_probes.is_empty() {
        return None;
    }
    let (filters, joins): (Vec<_>, Vec<_>) = conditions.iter().chain(local).cloned().partition(|p| {
        matches!(p, Predicate::Compare { left: Expr::Column(ColumnRef::Column(v)), right, .. }
            if v.relation.0 == 1 && !right.depends_on_row() && right.is_immutable() && p.is_immutable())
    });
    let [Predicate::Compare {
        left: a,
        right: b,
        operator,
        ..
    }] = joins.as_slice()
    else {
        return None;
    };
    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (key, outer) = match (a, b) {
        (Expr::Column(ColumnRef::Column(v)), expr) if v.relation.0 == 1 => (expr, v),
        (expr, Expr::Column(ColumnRef::Column(v))) if v.relation.0 == 1 => (expr, v),
        _ => return None,
    };
    let ty = key.try_return_type()?;
    if !ty.is_signed_integer() || outer.column_type.sql_type.oid() != ty.oid() {
        return None;
    }
    if let LogicalPlan::Scan {
        table, lock: None, ..
    } = &**left
    {
        if !(first_row && !filters.is_empty() || reverse && filters.is_empty())
            || table.index_hints.is_some()
            || table.sampling.is_some()
            || !matches!(key, Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 0)
        {
            return None;
        }
        return Some(Request {
            outer_id: outer.catalog_id()?.0,
            memoize: false,
            keys: vec![key.clone()],
            filters,
        });
    }
    if !filters.is_empty() {
        return None;
    }
    let LogicalPlan::Inline {
        input,
        lateral: false,
        ..
    } = &**left
    else {
        return None;
    };
    let LogicalPlan::Project { input, .. } = &**input else {
        return None;
    };
    let LogicalPlan::Set {
        values: false,
        operator: SetOperator::UnionAll,
        branches,
    } = &**input
    else {
        return None;
    };
    let mut keys = Vec::new();
    for (branch, state) in branches {
        if *state != SetBranchExecution::Read {
            return None;
        }
        let LogicalPlan::Project { input, columns, .. } = branch else {
            return None;
        };
        super::shape::logical_scan(input)?;
        if columns.iter().any(|c| !matches!(c.expression, Expr::Column(_))) {
            return None;
        }
        let mut valid = true;
        let mut used = false;
        let mut local = key.clone();
        local.substitute_columns(&mut |var, level| {
            let ColumnIdentity::Output(index) = var.identity else {
                valid = false;
                return None;
            };
            valid &= level == 0 && var.relation.0 == 0 && index.0 < columns.len();
            used = true;
            Some(columns.get(index.0)?.expression.clone())
        });
        if !valid || !used {
            return None;
        }
        keys.push(local);
    }
    Some(Request {
        outer_id: outer.catalog_id()?.0,
        memoize: false,
        keys,
        filters,
    })
}

/// Cost a filtered driver with repeated values against a full pass over
/// the other side. Keep all local filters, whether or not pushdown ran.
/// Only the single strict integer equality is replaced by the exact seek.
pub(super) fn repeated_lookup<C: PlanCatalog>(
    node: &LogicalPlan<'_>,
    filters: &[Predicate],
    catalog: &C,
) -> Result<Option<Request>, C::Error> {
    use crate::physical_planner::{cost, join};
    use query::RelationIndex;
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return Ok(None);
    };
    if !on_probes.is_empty() || catalog.locks_rows() {
        return Ok(None);
    }
    let (right, local) = match &**right {
        LogicalPlan::Filter { input, predicates } => (&**input, predicates.as_slice()),
        other => (other, &[][..]),
    };
    let (
        LogicalPlan::Scan {
            table: inner,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: driver,
            lock: None,
            ..
        },
    ) = (&**left, right)
    else {
        return Ok(None);
    };
    if [inner, driver].iter().any(|table| {
        table.sampling.is_some()
            || table.snapshot.is_some()
            || table.index_hints.is_some()
            || !catalog.can_reorder_scan(table)
    }) {
        return Ok(None);
    }
    let (restrictions, joins): (Vec<_>, Vec<_>) = local
        .iter()
        .chain(filters)
        .chain(conditions)
        .partition(|p| super::access::can_prefilter(p, RelationIndex(1)));
    let [test] = joins.as_slice() else {
        return Ok(None);
    };
    let Some((column, outer_id)) = super::access::join_equality(test, RelationIndex(1)) else {
        return Ok(None);
    };
    if !column.column_type.sql_type.is_signed_integer() || !test.is_immutable() {
        return Ok(None);
    }
    let Some(id) = column.catalog_id() else {
        return Ok(None);
    };
    let (Some(rows), Some(groups), Some(inner_rows), Some(inner_keys)) = (
        catalog.analyzed_rows(driver)?,
        catalog.estimated_groups(driver, outer_id)?,
        catalog.analyzed_rows(inner)?,
        catalog.estimated_join_keys(inner, id.0)?,
    ) else {
        return Ok(None);
    };
    let mut probes = f64::from(rows);
    for restriction in &restrictions {
        let Some(fraction) = join::selectivity(catalog, driver, restriction, f64::from(rows))?
        else {
            return Ok(None);
        };
        probes *= fraction;
    }
    if groups < 1. || f64::from(groups) >= probes || inner_keys < 1. {
        return Ok(None);
    }
    let rows = f64::from(inner_rows);
    let matches = rows / f64::from(inner_keys);
    let scan =
        cost::heap_pages(rows, catalog.estimated_payload(inner)?) + rows * cost::CPU_TUPLE_COST;
    let lookup = f64::from(groups) * (1. + matches) * catalog.random_page_cost()
        + probes * cost::CPU_OPERATOR_COST;
    if lookup >= scan {
        return Ok(None);
    }
    Ok(Some(Request {
        outer_id,
        memoize: true,
        keys: vec![Expr::Column(ColumnRef::Column(column))],
        filters: restrictions.into_iter().cloned().collect(),
    }))
}

impl Request {
    pub(super) fn bind<C: PlanCatalog>(
        &self,
        root: &mut Node<C::Table, C::Index>,
        outer: &Input<C::Table, C::Index>,
        catalog: &C,
    ) -> Result<Option<InnerReuse>, C::Error> {
        if !matches!(outer.source, Inner::Table(_)) {
            return Ok(None);
        }
        let Some(slot) = outer.slots.iter().position(|&id| id == self.outer_id) else {
            return Ok(None);
        };
        let children = match root {
            Node { kind: OperatorKind::Append { children }, .. } => &mut children[..],
            Node { kind: OperatorKind::Scan { .. }, .. } => std::slice::from_mut(root),
            _ => return Ok(None),
        };
        if children.len() != self.keys.len() {
            return Ok(None);
        }
        let mut paths = Vec::new();
        for (node, expr) in children.iter_mut().zip(&self.keys) {
            let scan = match node {
                Node { kind: OperatorKind::Projection { input, .. }, .. } => &mut **input,
                other => other,
            };
            let Node { kind: OperatorKind::Scan { table, access }, .. } = scan else {
                return Ok(None);
            };
            if !matches!(
                access,
                ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full))
            ) {
                return Ok(None);
            }
            let direct = match expr {
                Expr::Column(ColumnRef::Column(v)) => v.catalog_id(),
                _ => None,
            };
            if let Some(id) = direct {
                let index = if self.memoize {
                    catalog.strict_point_index(table, id.0)?
                } else {
                    catalog.covering_index(table, &[id.0], &[id.0])?
                };
                if let Some(path) = index.filter(|path| path.positions == [0]) {
                    paths.push((access, (path.storage, 0)));
                    continue;
                }
            }
            if self.memoize {
                return Ok(None);
            }
            let Some(index) = catalog.parameter_index(table, expr)? else {
                return Ok(None);
            };
            paths.push((access, index));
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
        Ok(Some(if self.memoize {
            InnerReuse::Memoize {
                slot: InputSlot(slot),
                column: self.outer_id,
            }
        } else {
            InnerReuse::Scan
        }))
    }
}

pub(super) fn reverse<T, I>(
    input: Node<T, I>,
    source: Inner<T, I>,
    output: Vec<ColumnDesc>,
    outer_width: usize,
    reuse: InnerReuse,
    predicates: Vec<std::sync::Arc<physical_expr::PhysicalExpr>>,
) -> Node<T, I> {
    let width = outer_width + output.len();
    let mut outer = super::outer_node(source);
    if !predicates.is_empty() {
        outer = Node::draft(OperatorKind::Filter {
            input: Box::new(outer),
            predicates: physical_expr::ExpressionGroup::predicates(predicates),
        });
    }
    let join = Node::draft(OperatorKind::Join {
        outer: Box::new(outer),
        inner: Inner::Query(Box::new(PhysicalPlan {
            root: input,
            output: RowLayout::new(output),
        })),
        method: JoinMethod::NestedLoop { probe: None },
        condition: JoinCondition {
            reuse,
            on_probes: Vec::new(),
            predicates: Default::default(),
            output: JoinOutput::Matches,
            left_nulls: None,
            lateral: true,
            parent_width: 0,
        },
    });
    let items = (outer_width..width)
        .chain(0..outer_width)
        .map(|i| ProjectionItem::Forward(InputSlot(i)))
        .collect();
    Node::draft(OperatorKind::Projection {
        input: Box::new(join),
        expressions: Projection::from_items(items, 0),
    })
}

/// A scalar returning a parent column needs only the matching keys from
/// the inner table. Keep every match, even when the output is constant,
/// so the normal scalar executor can reject a second row.
pub(super) fn scalar_key(catalog: &impl PlanCatalog, probe: &crate::RowProbe<'_>) -> Option<u64> {
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = &probe.input
    else {
        return None;
    };
    if probe.kind != query::SubqueryKind::Scalar
        || probe.independent
        || !matches!(probe.target.expression, Expr::OuterColumn { .. })
        || !probe.children.is_empty()
        || !probe.order.is_empty()
        || table.sampling.is_some()
        || table.index_hints.is_some()
        || table.snapshot.is_some()
        || !catalog.index_scans_enabled()
        || !catalog.can_reorder_scan(table)
    {
        return None;
    }
    let (column, parameter) = correlation(&probe.predicates)?;
    if column.generated || parameter.generated {
        return None;
    }
    Some(column.catalog_id()?.0)
}

fn correlation(filters: &[Predicate]) -> Option<(&query::Var, &query::Var)> {
    let [Predicate::Compare {
        left,
        right,
        operator,
        ..
    }] = filters
    else {
        return None;
    };
    if crate::access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (column, parameter) = match (left, right) {
        (
            Expr::Column(ColumnRef::Column(v)),
            Expr::OuterColumn {
                value: ColumnRef::Column(p),
                ..
            },
        )
        | (
            Expr::OuterColumn {
                value: ColumnRef::Column(p),
                ..
            },
            Expr::Column(ColumnRef::Column(v)),
        ) => (v, p),
        _ => return None,
    };
    let ty = &column.column_type.sql_type;
    (ty.is_signed_integer() && parameter.column_type.sql_type.oid() == ty.oid())
        .then_some((column, parameter))
}

pub(super) fn bind_scalar<C: PlanCatalog>(
    catalog: &C,
    id: u64,
    root: &mut Node<C::Table, C::Index>,
    bindings: &super::PhysicalExprBuilder<'_>,
    width: usize,
    filters: &[Predicate],
) -> Result<(), C::Error> {
    let Node { kind: OperatorKind::Scan { table, access }, .. } = root else {
        return Ok(());
    };
    let Some((slot, _)) = bindings.integer_correlation(filters, width) else {
        return Ok(());
    };
    let Some(path) = catalog
        .strict_point_index(table, id)?
        .filter(|p| p.positions == [0] && !p.fetch_heap)
    else {
        return Ok(());
    };
    *access = ScanAccess::Secondary {
        index: path.storage,
        key: IndexSearch::Outer {
            slot,
            position: 0,
            covered: true,
        },
    };
    Ok(())
}

/// The series contributes only multiplicity. A non-empty, constant range
/// guarantees that each driver row would have demanded the same scalar
/// result at least once, including a possible cardinality violation.
pub(super) fn repeat_after_lookup(
    catalog: &impl PlanCatalog,
    outer: &LogicalPlan<'_>,
    probes: &[(usize, crate::ScalarProbe<'_>)],
    spec: &super::ProjectionSpec<'_>,
) -> bool {
    let LogicalPlan::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = outer
    else {
        return false;
    };
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = &**left
    else {
        return false;
    };
    let LogicalPlan::FunctionScan {
        argument,
        probes: arguments,
        ordinality: false,
        ..
    } = &**right
    else {
        return false;
    };
    if !conditions.is_empty()
        || !on_probes.is_empty()
        || !arguments.is_empty()
        || !super::product::series_size(argument).is_some_and(|n| n > 1)
        || table.sampling.is_some()
        || table.snapshot.is_some()
        || table.index_hints.is_some()
        || !catalog.can_reorder_scan(table)
        || catalog.locks_rows()
        || !spec.filter.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.final_outputs.is_empty()
        || spec.hash_distinct
        || spec.distinct_on > 0
        || (!spec.distinct && spec.order.is_empty())
        || spec
            .order
            .iter()
            .any(|key| crate::key_output(&spec.projection, &key.expression).is_none())
    {
        return false;
    }
    let driver = |v: &query::Var| v.relation.0 == 0 && !v.generated && v.catalog_id().is_some();
    spec.projection
        .iter()
        .all(|target| match &target.expression {
            Expr::Column(ColumnRef::Column(v)) => driver(v),
            Expr::Subquery {
                kind: query::SubqueryKind::Scalar,
                width: 1,
                ..
            } => true,
            _ => false,
        })
        && probes.iter().all(|(_, probe)| {
            let crate::ScalarProbe::Rows(row) = probe else {
                return false;
            };
            scalar_key(catalog, row).is_some()
                && matches!(&row.target.expression, Expr::OuterColumn {
                levels: 1, value: ColumnRef::Column(v),
            } if driver(v))
                && correlation(&row.predicates).is_some_and(|(_, var)| driver(var))
        })
}

pub(super) fn covered_lookup<T, I>(probe: &physical_plan::ScalarProbe<T, I>) -> bool {
    let mut node = &probe.input;
    while let Some(child) = node.unary_input() {
        node = child;
    }
    matches!(
        node,
        Node { kind: OperatorKind::Scan {
            access: ScanAccess::Secondary {
                key: IndexSearch::Outer { covered: true, .. },
                ..
            },
            ..
        }, .. }
    )
}

/// A correlated arm can seek its own index before BindOuter prefixes
/// the row. Keep the original restriction to recheck every candidate.
pub(super) fn lateral_key<C: PlanCatalog>(
    catalog: &C,
    node: &LogicalPlan<'_>,
    filters: &[Predicate],
) -> Result<Option<u64>, C::Error> {
    let LogicalPlan::Scan {
        table, lock: None, ..
    } = node
    else {
        return Ok(None);
    };
    if !catalog.index_scans_enabled() || table.sampling.is_some() || table.index_hints.is_some() {
        return Ok(None);
    }
    let Some(id) = correlation(filters).and_then(|(column, _)| column.catalog_id()) else {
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
    let probe = catalog.random_page_cost() * f64::from(1. + rows / groups.max(1.));
    Ok((probe < f64::from(pages + rows * 0.01)).then_some(id.0))
}

pub(super) fn bind_lateral<C: PlanCatalog>(
    catalog: &C,
    id: u64,
    root: &mut Node<C::Table, C::Index>,
    parents: &[&[Vec<u64>]],
    slots: &[Vec<u64>],
    filters: &[Predicate],
) -> Result<(), C::Error> {
    let Node { kind: OperatorKind::Scan { table, access }, .. } = root else {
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
