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

//! A join to a caller can run after a local parameterized lookup. Keep
//! its equality outside the lookup, and evaluate the local search key once
//! per driving tuple instead of repeating the product for each caller.
use crate::{LogicalOperator, ScanBinding, Statistics, access, logical_plan::scan_at};
use query::{ColumnRef, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::Oid;

#[derive(Clone)]
pub struct Seek {
    pub value: Expr,
    pub key: Expr,
    pub column: u64,
    pub check: Predicate,
    pub method: Method,
}
#[derive(Clone, Copy)]
pub enum Method {
    Index(Oid),
    Hash,
    Loop,
}

pub(super) fn request<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
) -> Result<Option<Seek>, C::Error> {
    let Some((mut path, source)) = proof(node) else {
        return Ok(None);
    };
    catalog.prepare_access(source, &[])?;
    let keys = [path.column];
    path.method = if let Some(index) = catalog
        .ordered_access(source, &keys, &keys, true)?
        .filter(|p| p.positions == [0])
    {
        Method::Index(index.index)
    } else if catalog.join_methods().hash {
        Method::Hash
    } else {
        Method::Loop
    };
    Ok(Some(path))
}

fn join<'a, 's>(
    n: &'a LogicalOperator<'s>,
) -> Option<(
    &'a LogicalOperator<'s>,
    &'a LogicalOperator<'s>,
    &'a [Predicate],
)> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = n
    else {
        return None;
    };
    on_probes.is_empty().then_some((left, right, conditions))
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
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    match (left, right) {
        (Expr::Column(ColumnRef::Column(v)), e) if v.relation.0 == 2 => Some((left, e)),
        (e, Expr::Column(ColumnRef::Column(v))) if v.relation.0 == 2 => Some((right, e)),
        _ => None,
    }
}

fn proof<'a, 's>(n: &'a LogicalOperator<'s>) -> Option<(Seek, &'a ScanBinding<'s>)> {
    let (caller, arm, []) = join(n)? else {
        return None;
    };
    if !scan_at(caller, 0) {
        return None;
    }
    let LogicalOperator::Inline {
        lateral: true,
        input,
        row_presence: false,
        ..
    } = arm
    else {
        return None;
    };
    let LogicalOperator::Project {
        input,
        columns,
        final_outputs,
        ..
    } = input.as_ref()
    else {
        return None;
    };
    if !final_outputs.is_empty()
        || !columns
            .iter()
            .all(|t| matches!(t.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return None;
    }
    let LogicalOperator::Filter { input, predicates } = input.as_ref() else {
        return None;
    };
    let [lookup] = predicates.as_slice() else {
        return None;
    };
    let (l, r, on) = join(input)?;
    let (driver, single, seek, check) = if let [test] = on {
        let (driver, single, []) = join(l)? else {
            return None;
        };
        (driver, single, r, test)
    } else {
        let (single, seek, [test]) = join(r)? else {
            return None;
        };
        if !on.is_empty() {
            return None;
        }
        (l, single, seek, test)
    };
    if !scan_at(driver, 0) || !scan_at(seek, 2) {
        return None;
    }
    let (_, external) = equality(check)?;
    if !matches!(external,Expr::OuterColumn{levels:1,value:ColumnRef::Column(v)} if v.relation.0==0)
    {
        return None;
    }
    let LogicalOperator::Inline {
        input,
        lateral: true,
        row_presence: false,
        ..
    } = single
    else {
        return None;
    };
    let input = match input.as_ref() {
        LogicalOperator::Limit { limit, input } if limit.offset == 0 && limit.count.is_none() => {
            input.as_ref()
        }
        n => n,
    };
    let LogicalOperator::Project {
        columns,
        input,
        final_outputs,
        ..
    } = input
    else {
        return None;
    };
    let [item] = columns.as_slice() else {
        return None;
    };
    let Expr::OuterColumn {
        levels: 1,
        value: ColumnRef::Column(v),
    } = &item.expression
    else {
        return None;
    };
    if !matches!(**input, LogicalOperator::OneRow) || !final_outputs.is_empty() || v.relation.0 != 0
    {
        return None;
    }
    let value = Expr::Column(ColumnRef::Column(v.clone()));
    let (Expr::Column(ColumnRef::Column(index)), expr) = equality(lookup)? else {
        return None;
    };
    if !index.column_type.sql_type.is_signed_integer()
        || expr.sql_type()? != index.column_type.sql_type
        || expr.references_outer()
        || expr.uses_parameter()
        || !expr.is_immutable()
        || expr.contains_set_returning_call()
    {
        return None;
    }
    let mut key = expr.clone();
    let mut valid = true;
    let mut used = false;
    key.substitute_columns(&mut |col, level| {
        if level == 0
            && col.relation.0 == 1
            && matches!(col.identity,query::ColumnIdentity::Output(i) if i.0==0)
        {
            used = true;
            Some(value.clone())
        } else {
            valid &= level == 0 && col.relation.0 == 0;
            None
        }
    });
    if !valid || !used {
        return None;
    }
    let mut check = check.clone();
    check.substitute_columns(&mut |mut v, level| {
        if level == 1 {
            v.relation = RelationIndex(3);
            Some(Expr::Column(ColumnRef::Column(v)))
        } else {
            None
        }
    });
    let LogicalOperator::Scan { table, .. } = seek else {
        return None;
    };
    Some((
        Seek {
            method: Method::Loop,
            value,
            key,
            column: index.catalog_id()?.0,
            check,
        },
        table,
    ))
}
