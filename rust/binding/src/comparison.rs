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

//! Bind the implementation before rewriting predicates or choosing index access.

use query::{Expr, Comparison};
use crate::BindingCatalog;
use sql_types::postgres::Builtin;

pub(crate) fn resolve(
    catalog: &impl BindingCatalog,
    operator: Comparison,
    left: &Expr,
    right: &Expr,
) -> error::Result<Comparison> {
    if operator != Comparison::NullSafeEq {
        let integer = |expr: &Expr| {
            expr.logical_type()?.builtin().filter(|ty| {
                matches!(ty, Builtin::Int2 | Builtin::Int4 | Builtin::Int8)
            })
        };
        if let (Some(lhs), Some(rhs)) = (integer(left), integer(right)) {
            return catalog.resolve_comparison(operator, [lhs, rhs]);
        }
    }
    resolve_inputs(catalog, operator, [left, right])
}

pub(crate) fn membership(
    catalog: &impl BindingCatalog,
    negated: bool,
    subject: &Expr,
    values: &[Expr],
) -> error::Result<Comparison> {
    let op = if negated {
        Comparison::Ne
    } else {
        Comparison::Eq
    };
    if let [value] = values {
        return resolve(catalog, op, subject, value);
    }
    resolve_inputs(catalog, op, std::iter::once(subject).chain(values))
}

pub(crate) fn bounds(
    catalog: &impl BindingCatalog,
    subject: &Expr,
    lower: &Expr,
    upper: &Expr,
) -> error::Result<[Comparison; 2]> {
    Ok([
        resolve(catalog, Comparison::Ge, subject, lower)?,
        resolve(catalog, Comparison::Le, subject, upper)?,
    ])
}

/// Multi-value IN and coercible comparisons use one common signature.
/// The individual bound operands keep their original types.
fn resolve_inputs<'a>(
    catalog: &impl BindingCatalog,
    operator: Comparison,
    inputs: impl IntoIterator<Item = &'a Expr>,
) -> error::Result<Comparison> {
    if operator == Comparison::NullSafeEq {
        return Ok(operator);
    }
    let mut common = None;
    for expr in inputs {
        if matches!(expr, Expr::Null) {
            continue;
        }
        let Some(ty) = expr.logical_type().and_then(|t| t.builtin()).map(operand_type) else {
            return Ok(operator);
        };
        let Some(ty) = common_type(common.unwrap_or(ty), ty) else {
            return Ok(operator);
        };
        common = Some(ty);
    }
    match common {
        Some(ty) => catalog.resolve_comparison(operator, [ty; 2]),
        None => Ok(operator),
    }
}

pub(crate) fn operand_type(ty: Builtin) -> Builtin {
    match ty {
        Builtin::Varchar => Builtin::Text,
        Builtin::Regproc | Builtin::Regprocedure | Builtin::Regoperator | Builtin::Regclass => Builtin::Oid,
        _ => ty,
    }
}

fn common_type(left: Builtin, right: Builtin) -> Option<Builtin> {
    use Builtin::*;
    Some(match (left, right) {
        (Oid | Regproc | Regprocedure | Regoperator | Regclass, Oid | Regproc | Regprocedure | Regoperator | Regclass | Int2 | Int4 | Int8)
        | (Int2 | Int4 | Int8, Oid | Regproc | Regprocedure | Regoperator | Regclass) => Oid,
        (Bool, Bool | Int2 | Int4 | Int8) | (Int2 | Int4 | Int8, Bool) => Bool,
        (Name, Name | Text | Varchar) | (Text | Varchar, Name) => Name,
        (Char, Char | Text | Varchar) | (Text | Varchar, Char) => Char,
        (Int2, Int2) => Int2,
        (Int2 | Int4, Int2 | Int4) => Int4,
        (Int2 | Int4 | Int8, Int2 | Int4 | Int8) => Int8,
        (Bpchar, Bpchar) => Bpchar,
        (Text | Varchar | Bpchar, Text | Varchar | Bpchar) => Text,
        (Bytea, Bytea) => Bytea,
        _ => return None,
    })
}
