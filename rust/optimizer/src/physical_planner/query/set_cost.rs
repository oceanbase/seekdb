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

//! Estimate the cost of eliminating duplicates after pruning UNION arms.
use physical_plan::OperatorKind;
use super::{LogicalPlan, PlanCatalog};
use query::{ColumnRef, Expr, SetBranchExecution};
use sql_types::query::SetOperator;

fn projected_groups<C: PlanCatalog>(
    plan: &LogicalPlan<'_>,
    catalog: &C,
) -> Result<Option<f32>, C::Error> {
    let LogicalPlan::Project { input, columns, .. } = plan else {
        return Ok(None);
    };
    let LogicalPlan::Scan { table, .. } = &**input else {
        return Ok(None);
    };
    let [column] = columns.as_slice() else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(var)) = &column.expression else {
        return Ok(None);
    };
    let Some(id) = var.catalog_id() else {
        return Ok(None);
    };
    if table.sampling.is_some() || table.partitions.is_some() || table.snapshot.is_some() {
        return Ok(None);
    }
    catalog.estimated_groups(table, id.0)
}

/// An upper DISTINCT set operation emits at most one row per group.
/// Its result can be much smaller than the original table. Compare sorting
/// and hashing this stream using the default CPU operator and tuple costs.
pub(super) fn prefer_unique<C: PlanCatalog>(
    plan: &LogicalPlan<'_>,
    catalog: &C,
) -> Result<bool, C::Error> {
    let LogicalPlan::Project { input, .. } = plan else {
        return Ok(false);
    };
    let LogicalPlan::Set { operator, branches, values: false } = &**input else {
        return Ok(false);
    };
    if !matches!(operator, SetOperator::Except | SetOperator::Intersect) {
        return Ok(false);
    }
    let Some((first, SetBranchExecution::Read)) = branches.first() else {
        return Ok(false);
    };
    let Some(rows) = projected_groups(first, catalog)? else {
        return Ok(false);
    };
    Ok(sort_cheaper(rows))
}

/// A one-row projection contributes at most one tuple unless its target
/// list includes a set-returning expression.
pub(super) fn small_constant_union(branches: &[(LogicalPlan<'_>, SetBranchExecution)]) -> bool {
    let mut rows = 0.0;
    for (branch, state) in branches {
        if *state != SetBranchExecution::Read {
            continue;
        }
        let LogicalPlan::Project { columns, input, .. } = branch else {
            return false;
        };
        if !matches!(**input, LogicalPlan::OneRow)
            || columns.iter().any(|item| {
                item.expression.contains_set_returning_call()
                    || item
                        .sql_type
                        .as_ref()
                        .is_some_and(|ty| ty.oid() == sql_types::Oid::XID)
            })
        {
            return false;
        }
        rows += 1.0;
    }
    sort_cheaper(rows)
}

fn sort_cheaper(rows: f32) -> bool {
    // The grouping comparisons are common to both paths. Sorting pays
    // two operators per comparison plus one per retrieved tuple. Hash
    // aggregation pays a tuple cost per emitted row.
    const OPERATOR: f32 = 0.0025;
    const TUPLE: f32 = 0.01;
    let n = rows.max(2.0);
    let sort = OPERATOR * n * (2.0 * n.log2() + 1.0);
    sort < TUPLE * n
}

/// A DISTINCT parent may need only a prefix of each child's ordering.
/// Project away the unused suffix *after* local deduplication and merge the
/// sorted streams, leaving only adjacent duplicate removal to the parent.
pub(super) fn merge_ordered_prefix<T, I>(
    spec: &mut super::ProjectionSpec<'_>,
    child: &mut super::Input<T, I>,
) {
    use physical_plan::{Inner, Operator as Node, Projection};
    if !spec.distinct || spec.distinct_on > 0 || !spec.order.is_empty()
        || !spec.input_order.is_empty() || !spec.filter.is_empty()
        || !spec.group_keys.is_empty() || !spec.group_sets.is_empty() || !spec.having.is_empty()
        || spec.projection.is_empty() || !spec.projection.iter().enumerate().all(|(i,item)| {
            matches!(&item.expression, Expr::Column(ColumnRef::Column(var))
                if var.relation.0 == 0 && var.identity == query::ColumnIdentity::Output(query::OutputOrdinal(i)))
        })
    {
        return;
    }
    let Inner::Query(plan) = &mut child.source else {
        return;
    };
    let Node { kind: OperatorKind::Append { children }, .. } = &mut plan.root else {
        return;
    };
    let width = spec.projection.len();
    if width >= plan.output.len() || children.len() != 2 {
        return;
    }
    let mut order = None;
    for input in children.iter() {
        let Node { kind: OperatorKind::Distinct { input, .. }, .. } = input else {
            return;
        };
        let Node { kind: OperatorKind::Sort { keys, .. }, .. } = &**input else {
            return;
        };
        let Some(prefix) = keys.get(..width) else {
            return;
        };
        if !prefix
            .iter()
            .enumerate()
            .all(|(i, k)| k.slot.0 == i && !k.descending && !k.nulls_first)
        {
            return;
        }
        order = Some(prefix.to_vec());
    }
    let Some(keys) = order else { return };
    let project = |input| Node::draft(OperatorKind::Projection {
        input: Box::new(input),
        expressions: Projection::Prefix(width),
    });
    let [a, b] = std::mem::take(children)
        .try_into()
        .unwrap_or_else(|_| unreachable!("checked two streams"));
    plan.output = sql_types::RowLayout::new(plan.output.columns()[..width].to_vec());
    child.slots.truncate(width);
    plan.root = Node::draft(OperatorKind::MergeAppend {
        children: Box::new([project(a), project(b)]),
        input_layout: std::sync::Arc::new(plan.output.clone()),
        keys,
    });
    spec.input_order = (0..width).collect();
    spec.hash_distinct = false;
}
