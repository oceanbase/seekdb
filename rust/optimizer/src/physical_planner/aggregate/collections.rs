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

//! Choose worker ranges for collection and user aggregates. Consecutive
//! projections can forward a scan, but a lateral input has a separate scope.
use crate::physical_planner::scan::ParallelScan;
use crate::{LogicalOperator, ScanBinding, Statistics};
use query::{ColumnRef, Expr};
use sql_types::{Oid, postgres::builtins::procedure, query::SetOperator};

pub struct Parallel {
    pub source: Source,
    pub scan: ParallelScan,
}
pub enum Source {
    Table(Option<Oid>),
    Append,
    Records,
}

fn input<'a, 's>(mut node: &'a LogicalOperator<'s>) -> &'a LogicalOperator<'s> {
    while let LogicalOperator::Project { input, .. }
    | LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = node
    {
        node = input;
    }
    node
}

fn scan<'a, 's>(node: &'a LogicalOperator<'s>) -> Option<&'a ScanBinding<'s>> {
    match input(node) {
        LogicalOperator::Scan {
            table, lock: None, ..
        } if table.sampling.is_none() && table.index_hints.is_none() => Some(table),
        _ => None,
    }
}

/// Select the aggregate reached by walking the root's unary operators.
/// Joins and independent subplans establish their own worker boundaries.
pub(in crate::physical_planner) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
) -> Result<Option<Box<Parallel>>, C::Error> {
    let LogicalOperator::Aggregate {
        keys,
        sets,
        input: source,
        columns,
        ..
    } = node
    else {
        return Ok(None);
    };
    if !sets.is_empty() || !keys.is_empty() && !catalog.hash_aggregation_enabled() {
        return Ok(None);
    }
    if let LogicalOperator::Set {
        branches,
        operator: SetOperator::UnionAll,
        values: false,
        ..
    } = input(source)
    {
        if !keys.is_empty() {
            return Ok(None);
        }
        // A single range assignment must cover every branch. Take the
        // largest split set only when all branches admit parallel scans.
        let mut best: Option<ParallelScan> = None;
        for (branch, _) in branches {
            let Some(table) = scan(branch) else {
                return Ok(None);
            };
            catalog.prepare_access(table, &[])?;
            let Some(path) = catalog.parallel_access(table, false, true, branches.len())? else {
                return Ok(None);
            };
            if best
                .as_ref()
                .is_none_or(|p| p.splits.len() < path.splits.len())
            {
                best = Some(path);
            }
        }
        return Ok(best.map(|scan| {
            Box::new(Parallel {
                scan,
                source: Source::Append,
            })
        }));
    }
    let Some(table) = scan(source) else {
        return Ok(None);
    };
    let mut records = false;
    let mut collection = false;
    let mut single = None;
    for target in columns {
        target.expression.visit_group_inputs(&[], &mut |expr| {
            let Expr::Aggregate(call) = expr else {
                return;
            };
            let Some(function) = call.function else {
                return;
            };
            match function.oid {
                procedure::ARRAY_AGG | procedure::ARRAY_AGG_ARRAY => {
                    records |= call
                        .arguments
                        .first()
                        .and_then(Expr::sql_type)
                        .is_some_and(|t| t.oid() == Oid::RECORD);
                }
                procedure::STRING_AGG | procedure::STRING_AGG_BYTEA => {}
                oid if oid.0 >= Oid::FIRST_USER.0 => {}
                _ => return,
            }
            collection = true;
            if matches!(target.expression, Expr::Aggregate(_))
                && columns.len() == 1
                && keys.is_empty()
                && call.filter.is_none()
                && call.order.is_empty()
            {
                if let [Expr::Column(ColumnRef::Column(column))] = call.arguments.as_slice() {
                    single = column.catalog_id().map(|id| id.0);
                }
            }
        });
    }
    if !collection {
        return Ok(None);
    }
    catalog.prepare_access(table, &[])?;
    let Some(mut scan) = catalog.parallel_access(table, false, !records && keys.is_empty(), 1)?
    else {
        return Ok(None);
    };
    let source = if records {
        Source::Records
    } else {
        let index = match single {
            Some(column) if catalog.index_scans_enabled() => {
                catalog.parallel_aggregate_access(table, column, &mut scan)?
            }
            _ => None,
        };
        Source::Table(index)
    };
    Ok(Some(Box::new(Parallel { source, scan })))
}
