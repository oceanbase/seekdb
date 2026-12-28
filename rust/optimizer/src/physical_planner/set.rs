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

//! INTERSECT can build on either input, including for bag intersection.
//! Only the children move. The parent keeps the original names and types.
use crate::SetBranchExecution;
use crate::{LogicalOperator, Statistics};
use query::{ColumnRef, Expr};
use sql_types::query::SetOperator;

// For a plain column, ANALYZE gives a group estimate directly. Do not
// extrapolate through predicates, sampling or row-count restrictions.
fn projected_groups<C: Statistics>(
    catalog: &C,
    input: &LogicalOperator<'_>,
) -> Result<Option<f32>, C::Error> {
    use LogicalOperator::*;
    let projection = match input {
        Distinct { input, .. } => input.as_ref(),
        input => input,
    };
    let Project { columns, input, .. } = projection else {
        return Ok(None);
    };
    let Scan {
        table, lock: None, ..
    } = input.as_ref()
    else {
        return Ok(None);
    };
    let [target] = columns.as_slice() else {
        return Ok(None);
    };
    let Expr::Column(ColumnRef::Column(var)) = &target.expression else {
        return Ok(None);
    };
    let Some(column) = var.catalog_id() else {
        return Ok(None);
    };
    if table.sampling.is_some()
        || table.partitions.is_some()
        || table.snapshot.is_some()
        || !var.column_type.sql_type.is_signed_integer()
    {
        return Ok(None);
    }
    catalog.estimated_groups(table, column.0)
}

pub(crate) fn select<C: Statistics>(
    catalog: &C,
    node: &mut LogicalOperator<'_>,
) -> Result<(), C::Error> {
    use SetBranchExecution::Read;
    let LogicalOperator::Set {
        operator: SetOperator::Intersect | SetOperator::IntersectAll,
        branches,
        ..
    } = node
    else {
        return Ok(());
    };
    let [(left, Read), (right, Read)] = branches.as_slice() else {
        return Ok(());
    };
    let estimates = (
        projected_groups(catalog, left)?,
        projected_groups(catalog, right)?,
    );
    if matches!(estimates, (Some(left), Some(right)) if left > right) {
        branches.swap(0, 1);
    }
    Ok(())
}

/// Duplicate elimination is sensitive to the comparison semantics of
/// every projected type, including composites and transaction identifiers.
pub struct SetStrategy {
    pub method: SetMethod,
    pub hash_record: bool,
    pub hash_distinct: Option<bool>,
    pub live: usize,
    pub startup: bool,
    pub full_input: bool,
    pub arms: Vec<ArmOrder>,
}

#[derive(PartialEq, Eq)]
pub enum SetMethod {
    Append,
    MergeAppend,
    Hash,
    Sorted,
}

pub enum ArmOrder {
    Any,
    /// The scan can advertise this order while enumerating paths.
    Request(Vec<query::SortKey>),
    /// Sort the output after applying the arm's own ORDER BY and LIMIT.
    SortOutput,
}

pub(super) fn strategy<C: Statistics>(
    catalog: &C,
    input: &LogicalOperator<'_>,
    columns: &[query::TargetEntry<'_>],
    ordered: bool,
    goal: Option<u64>,
) -> Result<Option<SetStrategy>, C::Error> {
    use SetBranchExecution::{Pruned, Read};
    let LogicalOperator::Set {
        branches, operator, ..
    } = input
    else {
        return Ok(None);
    };
    let operator = *operator;
    let output = columns
        .iter()
        .map(|t| t.expression.projection_column())
        .collect::<Option<Vec<_>>>()
        .ok_or(crate::Unsupported)?;
    let mut hash_record = false;
    if operator != SetOperator::UnionAll && catalog.hash_aggregation_enabled() {
        for field in output
            .iter()
            .filter(|column| column.sql_type.is_composite())
        {
            hash_record = catalog.hashable_record(field.sql_type.oid())?;
            if !hash_record {
                break;
            }
        }
    }
    let hashable = !output.is_empty()
        && (catalog.hash_aggregation_enabled()
            || output
                .iter()
                .any(|c| c.sql_type.oid() == sql_types::Oid::XID))
        && output.iter().all(|column| {
            catalog.hashable_group_column(&column.sql_type)
                || hash_record && column.sql_type.is_composite()
                || !matches!(operator, SetOperator::Union | SetOperator::UnionAll)
                    && column.sql_type.builtin() == Some(sql_types::Oid::NAME)
        });
    let live = branches
        .iter()
        .filter(|(_, state)| *state != Pruned)
        .count();
    let mut hash_distinct = None;
    if operator == SetOperator::Union && hashable {
        let mut hash = !ordered || live == 1;
        if catalog.sort_enabled() {
            if live > 1 && small_constant_union(branches) {
                hash = false;
            }
            if live == 1 {
                if let Some((child, _)) = branches.iter().find(|(_, state)| *state == Read) {
                    if prefer_unique(child, catalog)? {
                        hash = false;
                    }
                }
            }
        }
        hash_distinct = Some(hash);
    }
    let method = match operator {
        SetOperator::Union if !output.is_empty() && !hashable && !ordered && live == 2
            && branches.iter().filter(|(_, state)| *state != Pruned).all(|(branch, _)| matches!(branch,
                LogicalOperator::Project { input, .. } if matches!(**input, LogicalOperator::Scan { .. }))) => SetMethod::MergeAppend,
        SetOperator::Union | SetOperator::UnionAll => SetMethod::Append,
        _ if hashable => SetMethod::Hash,
        _ => SetMethod::Sorted,
    };
    let sorted = matches!(method, SetMethod::MergeAppend | SetMethod::Sorted)
        && live == 2
        && !output.is_empty();
    let arms = branches
        .iter()
        .map(|(branch, _)| {
            if !sorted {
                return ArmOrder::Any;
            }
            match branch {
                LogicalOperator::Project { columns, input, .. }
                    if matches!(
                        **input,
                        LogicalOperator::Scan { .. } | LogicalOperator::Filter { .. }
                    ) && columns
                        .iter()
                        .all(|c| matches!(c.expression, Expr::Column(_))) =>
                {
                    ArmOrder::Request(
                        columns
                            .iter()
                            .map(|c| query::SortKey {
                                comparison: sql_types::query::SortComparison::Default,
                                expression: c.expression.clone(),
                                descending: false,
                                nulls_first: false,
                            })
                            .collect(),
                    )
                }
                _ => ArmOrder::SortOutput,
            }
        })
        .collect();
    Ok(Some(SetStrategy {
        method,
        live,
        hash_record,
        hash_distinct,
        arms,
        startup: operator == SetOperator::UnionAll && !ordered && goal == Some(1),
        full_input: operator != SetOperator::UnionAll || goal.is_none(),
    }))
}

fn input_groups<C: Statistics>(
    plan: &LogicalOperator<'_>,
    catalog: &C,
) -> Result<Option<f32>, C::Error> {
    let LogicalOperator::Project { input, columns, .. } = plan else {
        return Ok(None);
    };
    let LogicalOperator::Scan { table, .. } = &**input else {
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
fn prefer_unique<C: Statistics>(plan: &LogicalOperator<'_>, catalog: &C) -> Result<bool, C::Error> {
    let LogicalOperator::Project { input, .. } = plan else {
        return Ok(false);
    };
    let LogicalOperator::Set {
        operator,
        branches,
        values: false,
        ..
    } = &**input
    else {
        return Ok(false);
    };
    if !matches!(operator, SetOperator::Except | SetOperator::Intersect) {
        return Ok(false);
    }
    let Some((first, SetBranchExecution::Read)) = branches.first() else {
        return Ok(false);
    };
    let Some(rows) = input_groups(first, catalog)? else {
        return Ok(false);
    };
    Ok(sort_cheaper(rows))
}

/// A one-row projection contributes at most one tuple unless its target
/// list includes a set-returning expression.
fn small_constant_union(branches: &[(LogicalOperator<'_>, SetBranchExecution)]) -> bool {
    let mut rows = 0.0;
    for (branch, state) in branches {
        if *state != SetBranchExecution::Read {
            continue;
        }
        let LogicalOperator::Project { columns, input, .. } = branch else {
            return false;
        };
        if !matches!(**input, LogicalOperator::OneRow)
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
