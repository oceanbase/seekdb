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

//! Binding for a subscripted target in an INSERT or UPDATE.
use crate::{
    AssignmentValue, BindingCatalog, BindingContext, ColumnScope, Namespace, OperandInput,
};
use parser::Node;
use query::{Expr, LiteralForm};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::Oid;

#[derive(Clone, Copy)]
pub(crate) struct Subscript<'sql> {
    column: &'sql Node,
    keys: &'sql [Node],
}

impl<'sql> Subscript<'sql> {
    pub(crate) fn split(node: &'sql Node) -> (&'sql Node, Option<Self>) {
        match node.array_assignment_target() {
            Some((column, keys)) => (column, Some(Self { column, keys })),
            None => (node, None),
        }
    }

    pub(crate) fn bind(
        self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        catalog: &impl BindingCatalog,
        ty: Oid,
        value: AssignmentValue,
        value_offset: usize,
    ) -> error::Result<AssignmentValue> {
        let offset = self.column.span().start;
        let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
        let Some(element) = ty.array_element() else {
            let label = builtins.type_label(ty)?;
            return Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                format!("cannot subscript type {label} because it does not support subscripting"),
            )
            .at_offset(offset)
            .into());
        };
        if matches!(ty, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
            return Err(sql_error::unsupported());
        }
        let AssignmentValue::Scalar(value) = value else {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "cannot set an array element to DEFAULT",
            )
            .at_offset(offset)
            .into());
        };
        let rank = self.keys.len();
        let max = sql_types::postgres::Array::MAX_DIMENSIONS;
        if rank > max {
            return Err(Diagnostic::error(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("number of array dimensions ({rank}) exceeds the maximum allowed ({max})"),
            )
            .into());
        }
        let mut inputs = Vec::with_capacity(rank + 1);
        for key in self.keys {
            let index = OperandInput::read(key, context)
                .ok_or_else(sql_error::unsupported)?
                .bind(scope, context, ColumnScope::FieldList, catalog)?
                .ok_or_else(sql_error::unsupported)?;
            let position = key.span().start;
            let index = coerce(builtins, index, Oid::INT4, position).map_err(|e| {
                if e.downcast_ref::<Diagnostic>()
                    .is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH)
                {
                    Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "array subscript must have type integer",
                    )
                    .at_offset(position)
                    .into()
                } else {
                    e
                }
            })?;
            inputs.push(index);
        }
        let input = value.sql_type().and_then(|t| t.builtin());
        let value = coerce(builtins, value, element, value_offset).map_err(|e| {
            let Some(from) = input.filter(|_| e.downcast_ref::<Diagnostic>()
                .is_some_and(|d| d.state == SqlState::DATATYPE_MISMATCH)) else { return e };
            let Some(name) = self.column.column_path().and_then(|path| path.last()) else {return e};
            let mut report = Diagnostic::error(SqlState::DATATYPE_MISMATCH, format!(
                r#"subscripted assignment to "{}" requires type {} but expression is of type {}"#,
                String::from_utf8_lossy(name.as_text()), element.display_name(), from.display_name()));
            report.hint = Some("You will need to rewrite or cast the expression.".into());
            report.at_offset(offset).into()
        })?;
        inputs.push(value);
        Ok(AssignmentValue::ArrayElements {
            ranks: vec![rank],
            inputs,
        })
    }
}

// An untyped integer string is type input, even when no row qualifies.
// Keep its source position until the target type has been resolved.
fn coerce(
    catalog: &dyn crate::catalog::Builtins,
    mut value: Expr,
    target: Oid,
    offset: usize,
) -> error::Result<Expr> {
    if let Expr::Literal(literal) = &value {
        if literal.form != LiteralForm::Text || !matches!(target, Oid::INT2 | Oid::INT4) {
            return crate::type_rules::assignment_expression(catalog, value, target.sql_type());
        }
        let raw = std::str::from_utf8(&literal.bytes).map_err(|_| sql_error::invalid_row())?;
        let ty = target.display_name();
        let width = target
            .sql_type()
            .integer_width()
            .ok_or_else(sql_error::invalid_row)?;
        let (min, max) = width.bounds();
        let out_of_range = || {
            Diagnostic::error(
                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                format!(r#"value "{raw}" is out of range for type {ty}"#),
            )
            .at_offset(offset)
        };
        let parsed = raw
            .trim_ascii()
            .parse::<i128>()
            .map_err(|err| match err.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    out_of_range()
                }
                _ => Diagnostic::error(
                    SqlState::INVALID_TEXT_REPRESENTATION,
                    format!(r#"invalid input syntax for type {ty}: "{raw}""#),
                )
                .at_offset(offset),
            })?;
        if !(min..=max).contains(&parsed) {
            return Err(out_of_range().into());
        }
        value = Expr::SignedInteger {
            value: parsed as i64,
            length: 10,
            precision: 10,
        };
    }
    crate::type_rules::assignment_expression(catalog, value, target.sql_type())
}
