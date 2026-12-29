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

//! Choose all parameter probes together. An append with a missing arm
//! must keep its ordinary join, even if every other index is available.
use super::super::scan::choose::Demand;
use crate::{LogicalOperator, ScanBinding, SetBranchExecution, Statistics};
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate};
use sql_types::{Oid, query::SetOperator};

pub struct Parameterized {
    pub outer_id: u64,
    pub arms: Vec<(Oid, usize)>,
    pub filters: Vec<Predicate>,
}

pub(crate) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    demand: Demand<'_>,
) -> Result<Option<Parameterized>, C::Error> {
    if !catalog.join_methods().nested_loop || !catalog.index_scans_enabled() {
        return Ok(None);
    }
    let (input, grouped) = match node {
        LogicalOperator::Project { input, .. } | LogicalOperator::Window { input, .. } => {
            (input, false)
        }
        LogicalOperator::Aggregate { input, keys, .. } => (input, !keys.is_empty()),
        _ => return Ok(None),
    };
    let (join, filtered) = match input.as_ref() {
        LogicalOperator::Filter { input, predicates } => (input.as_ref(), !predicates.is_empty()),
        other => (other, false),
    };
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        ..
    } = join
    else {
        return Ok(None);
    };
    let first_row = (demand.startup || demand.limit.count == Some(1) && demand.limit.offset == 0)
        && demand.order.is_empty()
        && demand.distinct.is_none()
        && !grouped
        && !filtered;
    let reverse = match (&**left, &**right) {
        (LogicalOperator::Scan { table: a, .. }, LogicalOperator::Scan { table: b, .. })
            if !first_row && !filtered && !grouped =>
        {
            matches!((catalog.estimated_rows(a)?,catalog.estimated_rows(b)?),(Some(l),Some(r)) if r*4.0<l)
        }
        _ => false,
    };
    let Some(Request {
        outer_id,
        keys,
        filters,
    }) = request(join, first_row, reverse)
    else {
        return Ok(None);
    };
    if let LogicalOperator::Scan { table, .. } = &**left {
        catalog.prepare_access(table, &[])?;
    }
    let mut arms = Vec::with_capacity(keys.len());
    for (table, key) in keys {
        let column = match &key {
            Expr::Column(ColumnRef::Column(column)) => column.catalog_id(),
            _ => None,
        };
        if let Some(id) = column {
            if let Some(index) = catalog
                .ordered_access(table, &[id.0], &[id.0], true)?
                .filter(|index| index.positions == [0])
            {
                arms.push((index.index, 0));
                continue;
            }
        }
        let Some(index) = catalog.parameter_access(table, &key)? else {
            return Ok(None);
        };
        arms.push(index);
    }
    Ok(Some(Parameterized {
        outer_id,
        arms,
        filters,
    }))
}

struct Request<'a, 'sql> {
    outer_id: u64,
    keys: Vec<(&'a ScanBinding<'sql>, Expr)>,
    pub(super) filters: Vec<Predicate>,
}

fn request<'a, 'sql>(
    node: &'a LogicalOperator<'sql>,
    first_row: bool,
    reverse: bool,
) -> Option<Request<'a, 'sql>> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    let (right, local) = match right.as_ref() {
        LogicalOperator::Filter { input, predicates } if first_row => {
            (input.as_ref(), predicates.as_slice())
        }
        scan => (scan, &[][..]),
    };
    crate::logical_plan::logical_scan(right)?;
    if !on_probes.is_empty() {
        return None;
    }
    let (filters, joins): (Vec<_>, Vec<_>) = conditions.iter().chain(local).cloned().partition(|p| {
        matches!(p, Predicate::Compare { left: Expr::Column(ColumnRef::Column(v)), right, .. }
            if v.relation.0 == 1 && !right.depends_on_row() && right.is_immutable() && p.is_immutable())
    });
    let [
        Predicate::Compare {
            left: a,
            right: b,
            operator,
            ..
        },
    ] = joins.as_slice()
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
    if let LogicalOperator::Scan {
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
            keys: vec![(table, key.clone())],
            filters,
        });
    }
    if !filters.is_empty() {
        return None;
    }
    let LogicalOperator::Inline {
        input,
        lateral: false,
        ..
    } = &**left
    else {
        return None;
    };
    let LogicalOperator::Project { input, .. } = &**input else {
        return None;
    };
    let LogicalOperator::Set {
        values: false,
        operator: SetOperator::UnionAll,
        branches,
        ..
    } = &**input
    else {
        return None;
    };
    let mut keys = Vec::new();
    for (branch, state) in branches {
        if *state != SetBranchExecution::Read {
            return None;
        }
        let LogicalOperator::Project { input, columns, .. } = branch else {
            return None;
        };
        crate::logical_plan::logical_scan(input)?;
        if columns
            .iter()
            .any(|c| !matches!(c.expression, Expr::Column(_)))
        {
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
        let LogicalOperator::Scan { table, .. } = &**input else {
            return None;
        };
        keys.push((table, local));
    }
    Some(Request {
        outer_id: outer.catalog_id()?.0,
        keys,
        filters,
    })
}
