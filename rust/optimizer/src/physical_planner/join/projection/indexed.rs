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

use super::dimensions::join_key;
use crate::{ScanBinding, Statistics, access};
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::Oid;

#[derive(Clone)]
pub enum Lookup {
    Bitmap(Oid, Vec<Expr>),
    Computed(Oid, Expr),
    Tuple(Oid, Vec<Expr>),
}

fn equality(p: &Predicate) -> Option<(&Expr, &Expr)> {
    let Predicate::Compare {
        operator,
        left,
        right,
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || ![left, right]
            .iter()
            .all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer()))
    {
        return None;
    }
    let fact = |e: &Expr| matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation.0==0);
    match (fact(left), fact(right)) {
        (true, false) => Some((left, right)),
        (false, true) => Some((right, left)),
        _ => None,
    }
}

fn available(e: &Expr, order: [usize; 2], direct: bool) -> bool {
    if e.uses_parameter()
        || e.references_outer()
        || e.contains_set_returning_call()
        || (direct && !matches!(e, Expr::Column(ColumnRef::Column(_))))
    {
        return false;
    }
    let mut valid = true;
    e.clone().substitute_columns(&mut |v, _| {
        valid &= order.contains(&v.relation.0);
        None
    });
    valid
}

fn bitmap<'a>(p: &'a Predicate) -> Option<(&'a Expr, Option<Vec<Expr>>)> {
    if let Predicate::Logical {
        operator: query::LogicalOperator::Or,
        operands,
    } = p
    {
        let mut key = None;
        let mut parameters = Vec::new();
        for term in operands.iter() {
            let Expr::Predicate(p) = term else {
                return None;
            };
            let (column, expr) = equality(p)?;
            if key.replace(column).is_some_and(|k| k != column) {
                return None;
            }
            if !available(expr, [2, 3], true) {
                return None;
            }
            parameters.push(expr.clone());
        }
        Some((key?, Some(parameters)))
    } else {
        let (column, expr) = equality(p)?;
        available(expr, [2, 3], false).then_some((column, None))
    }
}
pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    table: &ScanBinding<'_>,
    first: &Predicate,
    second: &Predicate,
    build: usize,
    width: usize,
) -> Result<Option<Lookup>, C::Error> {
    if !catalog.index_scans_enabled() {
        return Ok(None);
    }
    if width == 4 {
        let Some((fact, keys)) = bitmap(second) else {
            return Ok(None);
        };
        catalog.prepare_access(table, &[])?;
        let Some((index, 0)) = catalog.parameter_access(table, fact)? else {
            return Ok(None);
        };
        return Ok(Some(if let Some(keys) = keys {
            Lookup::Bitmap(index, keys)
        } else {
            let Some((_, expr)) = equality(second) else {
                return Ok(None);
            };
            Lookup::Computed(index, expr.clone())
        }));
    }
    let (Some((a, _)), Some((b, _))) = (join_key(first, build), join_key(second, 3 - build)) else {
        return Ok(None);
    };
    if a == b {
        return Ok(None);
    }
    let ids = [a, b];
    catalog.prepare_access(table, &[])?;
    let Some(path) = catalog.ordered_access(table, &ids, &ids, false)? else {
        return Ok(None);
    };
    if path.fetch_heap || path.positions.len() != 2 {
        return Ok(None);
    }
    let order = [build, 3 - build];
    let mut keys = Vec::new();
    for p in [first, second] {
        let Some((_, expr)) = equality(p) else {
            return Ok(None);
        };
        if !available(expr, order, true) {
            return Ok(None);
        }
        keys.push(expr.clone());
    }
    Ok(Some(Lookup::Tuple(
        path.index,
        path.positions
            .into_iter()
            .map(|i| keys[i].clone())
            .collect(),
    )))
}
