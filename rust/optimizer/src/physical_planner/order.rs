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

//! Select ordered index streams in each base relation's column namespace.
use super::{scan::AccessMethod, search::Step};
use crate::path::{PathId, Paths};
use crate::{LogicalOperator, ScanBinding, SetBranchExecution, Statistics};
use query::{ColumnIdentity, ColumnRef, Expr};
use sql_types::{Oid, query::SetOperator};

#[derive(Clone, PartialEq, Eq)]
pub struct Merge {
    pub slot: usize,
    pub branches: Vec<Vec<(usize, Option<Oid>)>>,
}

fn inputs<'a, 's>(
    input: &'a LogicalOperator<'s>,
    order: &[query::SortKey],
    paths: &Paths<Step>,
    path: PathId,
) -> Option<(usize, Vec<(&'a ScanBinding<'s>, &'a Expr)>)> {
    let [key] = order else { return None };
    let LogicalOperator::Project {
        input: node,
        columns: targets,
        ..
    } = input
    else {
        return None;
    };
    if key.comparison != Default::default()
        || key.descending
        || key.nulls_first
        || targets
            .iter()
            .any(|t| t.expression.contains_set_returning_call())
    {
        return None;
    }
    let node = node.as_ref();
    let expr = match &key.expression {
        Expr::OutputRef { index, .. } => &targets.get(index.0)?.expression,
        other => other,
    };
    let Expr::Column(ColumnRef::Column(var)) = expr else {
        return None;
    };
    let ColumnIdentity::Output(index) = var.identity else {
        return None;
    };
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Project { input, columns, .. } = &**input else {
        return None;
    };
    // A conversion above Append must run before the final order is applied.
    if columns
        .iter()
        .any(|column| !matches!(column.expression, Expr::OutputRef { .. }))
    {
        return None;
    }
    let LogicalOperator::Set {
        values: false,
        operator: SetOperator::UnionAll,
        branches,
        ..
    } = &**input
    else {
        return None;
    };
    // Follow the selected Project -> Inline -> Project -> Set paths. Merge
    // replaces each serial full scan with ordered leaf streams. An arm that
    // already chose another access method must keep it and sort above Append.
    let first = |parent| paths.get(parent).inputs.get(0);
    let inline = first(path)?;
    let projection = first(inline)?;
    let set = paths.get(first(projection)?);
    let mut expressions = Vec::new();
    for (position, (branch, state)) in branches.iter().enumerate() {
        if *state != SetBranchExecution::Read {
            return None;
        }
        let LogicalOperator::Project { input, columns, .. } = branch else {
            return None;
        };
        let LogicalOperator::Scan {
            table, lock: None, ..
        } = &**input
        else {
            return None;
        };
        let arm = set.inputs.get(position)?;
        let Step::Scan(scan) = &paths.get(first(arm)?).strategy else {
            return None;
        };
        if !matches!(
            scan.access,
            AccessMethod::Base(values::PrimaryKeySelection::Full)
        ) || scan.gather.is_some()
            || table.sampling.is_some()
            || table.index_hints.is_some()
            || table.snapshot.is_some()
            || columns
                .iter()
                .any(|c| !c.expression.is_immutable() || c.expression.contains_set_returning_call())
        {
            return None;
        }
        expressions.push((table, &columns.get(index.0)?.expression));
    }

    Some((index.0, expressions))
}

pub(super) fn merge<C: Statistics>(
    catalog: &C,
    input: &LogicalOperator<'_>,
    order: &[query::SortKey],
    paths: &Paths<Step>,
    path: PathId,
) -> Result<Option<Box<Merge>>, C::Error> {
    let Some((slot, expressions)) = inputs(input, order, paths, path) else {
        return Ok(None);
    };
    if expressions.len() < 2 {
        return Ok(None);
    }
    let mut branches = Vec::with_capacity(expressions.len());
    let mut leaves = 0;
    let mut indexed = 0;
    for (table, expr) in expressions {
        let paths = catalog.ordered_leaves(table, expr)?;
        if paths.is_empty() {
            return Ok(None);
        }
        leaves += paths.len();
        indexed += paths.iter().filter(|p| p.1.is_some()).count();
        branches.push(paths);
    }
    // Keep one sort if most streams would need separate enforcers.
    Ok(
        (indexed > 0 && (!catalog.sort_enabled() || indexed * 2 >= leaves))
            .then(|| Box::new(Merge { slot, branches })),
    )
}

fn order_column<'a, 's>(node: &'a LogicalOperator<'s>) -> Option<(&'a ScanBinding<'s>, &'a Expr)> {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Order { input, keys, .. } = input.as_ref() else {
        return None;
    };
    let [key] = keys.as_slice() else { return None };
    let LogicalOperator::Project { input, columns, .. } = input.as_ref() else {
        return None;
    };
    let LogicalOperator::Scan { table, .. } = input.as_ref() else {
        return None;
    };
    if key.descending || key.nulls_first || key.comparison != Default::default() {
        return None;
    }
    let expr = match &key.expression {
        Expr::OutputRef { index, .. } => &columns.get(index.0)?.expression,
        other => other,
    };
    (matches!(expr, Expr::Column(_)) && expr.sql_type()?.is_signed_integer())
        .then_some((table, expr))
}

pub(super) fn inner<C: Statistics>(
    catalog: &C,
    node: &LogicalOperator<'_>,
) -> Result<Option<(usize, Oid)>, C::Error> {
    let Some((table, key)) = order_column(node) else {
        return Ok(None);
    };
    let paths = catalog.ordered_leaves(table, key)?;
    Ok(match paths.as_slice() {
        [(position, Some(index))] => Some((*position, *index)),
        _ => None,
    })
}
