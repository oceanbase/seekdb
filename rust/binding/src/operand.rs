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

//! Classify untyped operands and attach SQL source locations to input errors.

use crate::TemporalConverter;
use query::{BoundParameter, Expr, Function, LiteralForm};
use sql_types::{Oid, SqlType};

/// Preserve input identity until the consuming construct supplies a target.
/// A named user type is known even if it has no built-in execution kernel.
pub(super) enum InputType<'a> {
    Known(&'a SqlType),
    String(&'a [u8]),
    Null,
    Parameter(usize),
    Row,
    Unresolved,
}

impl<'a> InputType<'a> {
    pub(super) fn of(expr: &'a Expr) -> Self {
        match expr {
            Expr::Literal(lit) if lit.form == LiteralForm::Text => Self::String(&lit.bytes),
            Expr::Collate { value, target } => match Self::of(value) {
                unknown @ (Self::String(_) | Self::Null) => unknown,
                _ => Self::Known(target),
            },
            Expr::Null => Self::Null,
            Expr::Parameter(BoundParameter::Prepare {
                index,
                sql_type: None,
            }) => Self::Parameter(*index),
            Expr::Row(_) => Self::Row,
            Expr::Call {
                function: Function::Record,
                return_type,
                ..
            } if return_type.record_fields().is_some() => Self::Row,
            Expr::Quantified { query, .. } => Self::of(query),
            _ => expr.try_return_type().map_or(Self::Unresolved, Self::Known),
        }
    }

    fn base_oid(&self) -> Option<Oid> {
        match self {
            Self::Known(ty) => Some(ty.base_type().oid()),
            Self::Row => Some(Oid::RECORD),
            Self::Null | Self::String(_) | Self::Parameter(_) => None,
            Self::Unresolved => Some(Oid::INVALID),
        }
    }
}

pub(super) fn input(expr: &Expr) -> Option<Oid> {
    InputType::of(expr).base_oid()
}

/// Column input follows the domain's storage declaration in both INSERT and UPDATE.
pub(crate) fn validate_assignment(
    expr: &Expr,
    column: &SqlType,
    offset: usize,
    temporal: Option<&dyn TemporalConverter>,
) -> error::Result<()> {
    let target = column.base_type();
    validate_literal(expr, target.oid(), target.typmod(), Some(offset), temporal)
}

/// Keep the original expression for deparsing and dependency tracking.
pub(crate) fn validate_literal(
    expr: &Expr,
    target: Oid,
    modifier: i32,
    position: Option<usize>,
    temporal: Option<&dyn TemporalConverter>,
) -> error::Result<()> {
    let InputType::String(bytes) = InputType::of(expr) else {
        return Ok(());
    };
    let result = sql_function::conversion::validate_literal(bytes, target, modifier, || {
        temporal.map(|session| (session.date_order(), session.has_zone_history()))
    });
    match result {
        Ok(_) => Ok(()),
        Err(sql_function::FunctionError::Function(report)) => Err(match position {
            Some(offset) => report.at_offset(offset).into(),
            None => (*report).into(),
        }),
        Err(_) => Err(sql_error::invalid_row()),
    }
}
