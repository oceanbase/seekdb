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

//! Evaluate single-sided scalar subqueries once per input row. Keep the
//! subplan so a rejected one-row input still returns SQL NULL.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{
    InnerReuse, JoinCondition, JoinMethod, JoinOutput, PhysicalPlan, Projection, ProjectionItem,
};
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::{RowLayout, SqlType};
use std::collections::BTreeMap;

#[derive(Default)]
struct Side {
    ids: Vec<usize>,
    filters: Vec<Predicate>,
    keys: Vec<Expr>,
}

#[derive(Default)]
pub(super) struct Path {
    sides: [Side; 2],
    residual: Vec<Predicate>,
}

/// A table-free scalar returns at most one row. Its target and every
/// qualification must reference the same immediate outer relation.
fn dependency(probe: &crate::ScalarProbe<'_>) -> Option<(usize, bool)> {
    let crate::ScalarProbe::Rows(row) = probe else {
        return None;
    };
    let target = &row.target.expression;
    if row.kind != query::SubqueryKind::Scalar
        || row.independent
        || row.distinct
        || !matches!(row.input, LogicalPlan::OneRow)
        || !row.children.is_empty()
        || row.limit.count.is_some()
        || row.limit.offset != 0
        || !row.order.is_empty()
        || !target.try_return_type()?.is_signed_integer()
        || !target.is_immutable()
        || target.contains_set_returning_call()
        || target.contains_window()
        || target.contains_aggregate()
        || !row.predicates.iter().all(Predicate::is_immutable)
    {
        return None;
    }
    // Immutability alone does not make early evaluation safe. In particular,
    // a division or cast can fail on rows with no matching partner.
    fn integer(expr: &Expr, side: &mut Option<usize>) -> bool {
        match expr {
            Expr::SignedInteger { .. } => true,
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(var),
            } => {
                var.relation.0 < 2
                    && var.catalog_id().is_some()
                    && var.column_type.sql_type.is_signed_integer()
                    && *side.get_or_insert(var.relation.0) == var.relation.0
            }
            _ => false,
        }
    }
    let mut side = None;
    // Only a plain integer value is safe to evaluate before the join.
    // Even immutable arithmetic (including multiplication) may throw.
    let safe = match target {
        Expr::Call {
            sql: None,
            operands,
            ..
        } if operands.iter().all(|arg| integer(arg, &mut side)) => false,
        _ if integer(target, &mut side) => true,
        _ => return None,
    };
    for predicate in &row.predicates {
        let Predicate::Compare {
            operator,
            left,
            right,
            ..
        } = predicate
        else {
            return None;
        };
        access::key_comparison(*operator)?;
        if !integer(left, &mut side) || !integer(right, &mut side) {
            return None;
        }
    }
    Some((side?, safe))
}

impl Path {
    pub(super) fn choose(
        catalog: &impl PlanCatalog,
        outer: &LogicalPlan<'_>,
        filters: &[Predicate],
        probes: &[(usize, crate::ScalarProbe<'_>)],
    ) -> Option<Self> {
        let LogicalPlan::Join {
            left,
            right,
            kind: query::JoinKind::Inner,
            lock: None,
            conditions,
            on_probes,
        } = outer
        else {
            return None;
        };
        if probes.is_empty() || !on_probes.is_empty() || catalog.locks_rows() {
            return None;
        }
        for (position, input) in [left, right].into_iter().enumerate() {
            let LogicalPlan::Scan {
                table,
                relation,
                lock: None,
            } = &**input
            else {
                return None;
            };
            if relation.0 != position
                || table.sampling.is_some()
                || table.snapshot.is_some()
                || table.index_hints.is_some()
                || !catalog.can_reorder_scan(table)
            {
                return None;
            }
        }
        let mut path = Self::default();
        let mut dependencies = BTreeMap::new();
        for (id, probe) in probes {
            dependencies.insert(*id, dependency(probe)?);
        }
        let mut deferred = false;
        let mut local_ids = BTreeMap::new();
        for test in conditions.iter().chain(filters) {
            let Predicate::Compare {
                left,
                right,
                operator,
                ..
            } = test
            else {
                return None;
            };
            let comparison = access::key_comparison(*operator)?;
            if !operator.is_immutable() {
                return None;
            }
            let mut side = |expr: &Expr| match expr {
                Expr::Column(ColumnRef::Column(var)) if var.relation.0 < 2 => Some(var.relation.0),
                Expr::Subquery {
                    index,
                    width: 1,
                    kind: query::SubqueryKind::Scalar,
                    ..
                } => {
                    let (side, safe) = dependencies.remove(index)?;
                    deferred |= !safe;
                    Some(side)
                }
                _ => None,
            };
            let (left_side, right_side) = match (left, right) {
                (Expr::SignedInteger { .. }, expr) | (expr, Expr::SignedInteger { .. }) => {
                    let local = side(expr)?;
                    (local, local)
                }
                _ => (side(left)?, side(right)?),
            };
            // Plain join keys already participate in index selection. A
            // scalar local filter must not replace an indexed probe with a
            // full build and potentially a rescan for every outer row.
            if left_side != right_side
                && comparison == Comparison::Eq
                && matches!((left, right), (Expr::Column(_), Expr::Column(_)))
            {
                return None;
            }
            // Only reorder a prefix of total integer comparisons. From the
            // first potentially failing test onward preserve short circuiting,
            // even for later keys that would be safe in isolation.
            deferred |= !left.try_return_type()?.is_signed_integer()
                || !right.try_return_type()?.is_signed_integer()
                || (left_side != right_side && comparison != Comparison::Eq);
            if deferred {
                path.residual.push(test.clone());
                continue;
            }
            for (expr, side) in [(left, left_side), (right, right_side)] {
                if let Expr::Subquery { index, .. } = expr {
                    local_ids.insert(*index, side);
                }
            }
            if left_side == right_side {
                path.sides[left_side].filters.push(test.clone());
            } else {
                path.sides[left_side].keys.push(left.clone());
                path.sides[right_side].keys.push(right.clone());
            }
        }
        if !dependencies.is_empty() || local_ids.is_empty() || path.sides[0].keys.is_empty() {
            return None;
        }
        // Keep slot assignment in the same order as the probe partition.
        for (id, _) in probes {
            if let Some(&side) = local_ids.get(id) {
                path.sides[side].ids.push(*id);
            }
        }
        Some(path)
    }

    pub(super) fn build<'sql, C: PlanCatalog>(
        self,
        outer: LogicalPlan<'sql>,
        probes: Vec<(usize, crate::ScalarProbe<'sql>)>,
        spec: ProjectionSpec<'sql>,
        limit: crate::RowLimit,
        catalog: &mut C,
    ) -> Result<PlannedQuery<'sql, C::Table, C::Index>, C::Error> {
        let LogicalPlan::Join { left, right, .. } = outer else {
            return Err(Unsupported.into());
        };
        let mut parameters = BTreeMap::new();
        let left = input(*left, &[], &[], &[], catalog, &mut parameters)?;
        let right = input(*right, &[], &[], &[], catalog, &mut parameters)?;
        let [left_side, right_side] = self.sides;
        let (left_probes, remaining): (Vec<_>, Vec<_>) = probes
            .into_iter()
            .partition(|(id, _)| left_side.ids.contains(id));
        let (right_probes, delayed): (Vec<_>, Vec<_>) = remaining
            .into_iter()
            .partition(|(id, _)| right_side.ids.contains(id));
        let (delayed_ids, delayed): (Vec<_>, Vec<_>) = delayed.into_iter().unzip();
        let left = left_side.bind(left, left_probes, false, catalog, &mut parameters)?;
        let right = right_side.bind(right, right_probes, true, catalog, &mut parameters)?;
        let widths = (left.plan.output.len(), right.plan.output.len());
        let keys = left.keys.into_iter().zip(right.keys).collect();
        let slots = [left.slots, right.slots];
        let mut bindings =
            PhysicalExprBuilder::correlated(&[], &slots).with_scalar_ids(delayed_ids);
        let mut root = Operator::draft(OperatorKind::Join {
            outer: Box::new(left.plan.root),
            inner: Inner::Query(Box::new(right.plan)),
            method: JoinMethod::HashPairs {
                keys,
                build_left: false,
                widths,
            },
            condition: JoinCondition {
                output: JoinOutput::Matches,
                reuse: InnerReuse::ScalarHash,
                predicates: Default::default(),
                on_probes: Vec::new(),
                lateral: false,
                parent_width: 0,
                left_nulls: None,
            },
        });
        // Strip both sets of private subplan slots before addressing the
        // joined row in the original scope.
        let items = (0..slots[0].len())
            .chain(widths.0..widths.0 + slots[1].len())
            .map(|slot| ProjectionItem::Forward(InputSlot(slot)))
            .collect();
        root = Operator::draft(OperatorKind::Projection {
            input: Box::new(root),
            expressions: Projection::from_items(items, 0),
        });
        if !delayed.is_empty() {
            let probes = build_probes(delayed, &[&slots], true, catalog, &mut parameters)?;
            root = Operator::draft(OperatorKind::ScalarApply {
                outer: Box::new(root),
                probes,
            });
        }
        if !self.residual.is_empty() {
            let terms = self
                .residual
                .iter()
                .map(|p| bindings.predicate(p))
                .collect::<Result<_, _>>()?;
            wrap_filter(&mut root, terms);
        }
        let mut plan = builder::project_query(spec, bindings, root, limit)?;
        plan.parameter_types.extend(parameters);
        Ok((
            plan,
            ColumnOrigins::Relations(vec![left.origin, right.origin]),
        ))
    }
}

struct Bound<T, I> {
    plan: PhysicalPlan<T, I>,
    keys: Vec<InputSlot>,
    slots: Vec<u64>,
    origin: ColumnOrigin,
}

impl Side {
    fn bind<C: PlanCatalog>(
        self,
        scan: Input<C::Table, C::Index>,
        probes: Vec<(usize, crate::ScalarProbe<'_>)>,
        right: bool,
        catalog: &mut C,
        parameters: &mut BTreeMap<usize, SqlType>,
    ) -> Result<Bound<C::Table, C::Index>, C::Error> {
        let mut columns = vec![];
        scan.append_columns(&mut columns)?;
        let mut layout = vec![Vec::new(); usize::from(right)];
        layout.push(scan.slots.clone());
        let mut bindings = PhysicalExprBuilder::join(layout.iter().map(Vec::as_slice).collect())
            .with_scalar_ids(self.ids);
        let mut root = outer_node(scan.source);
        if !probes.is_empty() {
            let mut local = Vec::new();
            for (_, probe) in probes {
                let crate::ScalarProbe::Rows(row) = &probe else {
                    return Err(Unsupported.into());
                };
                let result_type = row.target.expression.try_return_type().ok_or(Unsupported)?;
                columns.push(sql_types::ColumnDesc::new(result_type.clone(), true));
                local.push(probe);
            }
            let probes = build_probes(local, &[&layout], true, catalog, parameters)?;
            root = Operator::draft(OperatorKind::ScalarApply {
                outer: Box::new(root),
                probes,
            });
        }
        if !self.filters.is_empty() {
            let terms = self
                .filters
                .iter()
                .map(|p| bindings.predicate(p))
                .collect::<Result<_, _>>()?;
            wrap_filter(&mut root, terms);
        }
        let mut keys = vec![];
        for expr in self.keys {
            keys.push(
                bindings
                    .expression(&expr)?
                    .input_slot()
                    .ok_or(Unsupported)?,
            );
        }
        parameters.extend(bindings.parameter_types());
        Ok(Bound {
            plan: PhysicalPlan {
                root,
                output: RowLayout::new(columns),
            },
            keys,
            slots: scan.slots,
            origin: scan.origin,
        })
    }
}
