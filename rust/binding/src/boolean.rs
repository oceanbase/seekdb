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

//! Boolean coercion is part of analysis, before constant folding or qual splitting.
//! Consumers such as CHECK and WHERE decide separately how to treat UNKNOWN.
use crate::{catalog::Builtins, overload};
use query::{BoundParameter, Expr, LiteralForm};
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    postgres::{parse_boolean, routines::Coercion},
    Oid,
};

pub(crate) fn offset(mut node: &parser::Node) -> usize {
    while node.kind() == parser::NodeKind::Parenthesized {
        node = parser::expression::parenthesized_expression(node);
    }
    node.span().start
}

/// The label names the immediate construct, e.g. AND inside WHERE.
pub(crate) fn coerce(
    catalog: &dyn Builtins,
    value: Expr,
    label: &str,
    position: usize,
) -> error::Result<Expr> {
    let mismatch = |ty: &str| {
        Diagnostic::error(
            SqlState::DATATYPE_MISMATCH,
            format!("argument of {label} must be type boolean, not type {ty}"),
        )
        .at_offset(position)
    };
    match &value {
        Expr::Literal(literal) if literal.form == LiteralForm::Text => {
            let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
            return parse_boolean(raw).map(Expr::Boolean).ok_or_else(|| {
                Diagnostic::error(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    format!(r#"invalid input syntax for type boolean: "{raw}""#),
                )
                .at_offset(position)
                .into()
            });
        }
        Expr::Row(_)
        | Expr::Call {
            function: query::Function::Record,
            ..
        } => return Err(mismatch("record").into()),
        Expr::Parameter(BoundParameter::Prepare { sql_type: None, .. }) | Expr::Null => {}
        _ => {
            let ty = value.try_return_type().ok_or_else(sql_error::unsupported)?;
            let source = ty.base_type().oid();
            if source != Oid::BOOL && !overload::can_assign(catalog, source, Oid::BOOL)? {
                return Err(mismatch(&catalog.type_label(ty.oid())?).into());
            }
            if value.contains_set_returning_call() {
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    format!("argument of {label} must not return a set"),
                )
                .at_offset(position)
                .into());
            }
            if ty.oid() == Oid::BOOL {
                return Ok(value);
            }
        }
    }
    overload::coerce(catalog, value, Oid::BOOL.sql_type(), Coercion::Assignment)
}
