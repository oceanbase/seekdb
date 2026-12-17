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
use ::sql_types::postgres::Oid;

pub(crate) fn resolve(
    catalog: &impl BindingCatalog,
    operator: Comparison,
    left: &Expr,
    right: &Expr,
) -> error::Result<Comparison> {
    if operator != Comparison::NullSafeEq {
        let integer = |expr: &Expr| {
            expr.sql_type()?.builtin().filter(|ty| {
                matches!(*ty, Oid::INT2 | Oid::INT4 | Oid::INT8)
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
        let Some(ty) = expr.sql_type().and_then(|t| t.builtin()).map(operand_type) else {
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

pub(crate) fn operand_type(ty: Oid) -> Oid {
    match ty {
        Oid::VARCHAR => Oid::TEXT,
        Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR => Oid::OID,
        _ => ty,
    }
}

fn common_type(left: Oid, right: Oid) -> Option<Oid> {
    let integer = |oid| matches!(oid, Oid::INT2 | Oid::INT4 | Oid::INT8);
    let identity = |oid| matches!(oid, Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR);
    if identity(left) && (identity(right) || integer(right)) || integer(left) && identity(right) {
        return Some(Oid::OID);
    }
    Some(match (left, right) {
        (Oid::BOOL, ty) | (ty, Oid::BOOL) if ty == Oid::BOOL || integer(ty) => Oid::BOOL,
        (Oid::NAME, Oid::NAME | Oid::TEXT) | (Oid::TEXT, Oid::NAME) => Oid::NAME,
        (Oid::CHAR, Oid::CHAR | Oid::TEXT) | (Oid::TEXT, Oid::CHAR) => Oid::CHAR,
        (Oid::INT2, Oid::INT2) => Oid::INT2,
        (Oid::INT2 | Oid::INT4, Oid::INT2 | Oid::INT4) => Oid::INT4,
        (a, b) if integer(a) && integer(b) => Oid::INT8,
        (Oid::BPCHAR, Oid::BPCHAR) => Oid::BPCHAR,
        (Oid::TEXT | Oid::BPCHAR, Oid::TEXT | Oid::BPCHAR) => Oid::TEXT,
        (Oid::BYTEA, Oid::BYTEA) => Oid::BYTEA,
        _ => return None,
    })
}
