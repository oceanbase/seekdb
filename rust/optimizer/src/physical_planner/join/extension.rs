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

//! Probe alternatives for a coalesced key and for a derived group.
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, Predicate};
use sql_types::Oid;

fn parameter(width: usize, conditions: &[Predicate]) -> Option<u64> {
    let [
        Predicate::Compare {
            left,
            right,
            operator,
            ..
        },
    ] = conditions
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let (var, args) = match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), Expr::Coalesce { operands, .. })
        | (Expr::Coalesce { operands, .. }, Expr::Column(ColumnRef::Column(v))) => (v, operands),
        _ => return None,
    };
    if var.relation.0 != width || !var.column_type.sql_type.is_signed_integer() {
        return None;
    }
    if args.iter().all(|arg|matches!(arg,Expr::Column(ColumnRef::Column(v)) if v.relation.0<width&&v.column_type.sql_type.is_signed_integer())){
        Some(var.catalog_id()?.0)
    }else{None}
}

pub(super) fn coalesced<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    conditions: &[Predicate],
    width: usize,
) -> Result<Option<Oid>, C::Error> {
    let LogicalOperator::Scan { table, .. } = node else {
        return Ok(None);
    };
    let Some(column) = parameter(width, conditions) else {
        return Ok(None);
    };
    catalog.prepare_access(table, &[])?;
    Ok(catalog
        .ordered_access(table, &[column], &[column], true)?
        .filter(|p| p.positions == [0])
        .map(|p| p.index))
}

#[derive(Clone, Copy)]
pub enum Retained {
    Hash,
    Distinct,
    Group {
        output: usize,
        index: Oid,
        fetch_heap: bool,
    },
}

pub(super) fn retained<C: Statistics>(
    catalog: &C,
    right: &LogicalOperator<'_>,
    conditions: &[Predicate],
) -> Result<Option<Retained>, C::Error> {
    use LogicalOperator::*;
    let Inline {
        input,
        lateral: false,
        ..
    } = right
    else {
        return Ok(None);
    };
    let [
        Predicate::Compare {
            operator,
            left,
            right,
            ..
        },
    ] = conditions
    else {
        return Ok(None);
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return Ok(None);
    }
    let methods = catalog.join_methods();
    let hash = methods.hash.then_some(Retained::Hash);
    let (input, columns, keys, sets) = match input.as_ref() {
        Aggregate {
            input,
            columns,
            keys,
            sets,
            ..
        } => (input, columns, keys, sets),
        Distinct { .. } if methods.merge && catalog.sort_enabled() => {
            return Ok(Some(Retained::Distinct));
        }
        _ => return Ok(None),
    };
    if !sets.is_empty() {
        return Ok(hash);
    }
    if keys.is_empty()
        || !methods.merge
        || !catalog.sort_enabled()
        || !catalog.index_scans_enabled()
    {
        return Ok(None);
    }
    let Scan { table, .. } = input.as_ref() else {
        return Ok(None);
    };
    let Some(output) = [left, right].into_iter().find_map(|expr| {
        let Expr::Column(ColumnRef::Column(v)) = expr else {
            return None;
        };
        let ColumnIdentity::Output(index) = v.identity else {
            return None;
        };
        (v.relation.0 == 1).then_some(index.0)
    }) else {
        return Ok(None);
    };
    let Some(ids) = columns
        .iter()
        .map(|entry| {
            let Expr::Column(ColumnRef::Column(v)) = &entry.expression else {
                return None;
            };
            Some(v.catalog_id()?.0)
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(&id) = ids.get(output) else {
        return Ok(None);
    };
    // Resolve functional dependencies on the same logical keys as the
    // aggregate planner. The raw GROUP BY can still include dependents.
    let Some(groups) = keys
        .iter()
        .map(|key| match &key.expression {
            Expr::OutputRef { index, .. } => ids.get(index.0).copied(),
            Expr::Column(ColumnRef::Column(v)) => Some(v.catalog_id()?.0),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    if groups != [id] && catalog.grouping_key(table, &groups)?.as_deref() != Some(&[id][..]) {
        return Ok(None);
    }
    Ok(catalog
        .ordered_access(table, &[id], &[id], true)?
        .filter(|p| p.positions == [0])
        .map(|path| Retained::Group {
            output,
            index: path.index,
            fetch_heap: path.fetch_heap || ids.iter().any(|&c| c != id),
        }))
}
