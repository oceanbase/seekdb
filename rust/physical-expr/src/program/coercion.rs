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

//! Coercions bind SQL descriptors and overflow policy once. They consume
//! just one slot, including conversions that need execution-time services.

use crate::{
    assignment,
    evaluate::{
        assign_character, assign_floating, assign_text, cast_integer, convert_charset,
        decimal_operand,
    },
    Error, EvalContext, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue,
};
use charset::TextCollation;
use sql_function::conversion;
use sql_types::{IntegerWidth, SqlType};
use std::sync::Arc;
use values::{OverflowPolicy, ScalarValueView};

pub(crate) struct Coercion {
    source: SqlType,
    action: Action,
}

enum Action {
    BinaryCast(SqlType),
    Convert(SqlType),
    Collate(SqlType),
    AssignFloating(SqlType, OverflowPolicy),
    AssignCharacter(SqlType, OverflowPolicy),
    AssignText(SqlType, OverflowPolicy),
    AssignBinary(u32, OverflowPolicy),
    ToBinary,
    ConvertCharset(TextCollation),
    CastInteger(IntegerWidth, OverflowPolicy),
    AssignSqlValue(SqlType),
    AssignDecimal(SqlType, OverflowPolicy),
}

impl Coercion {
    pub(crate) fn bind(expr: &PhysicalExpr) -> Option<(&Arc<PhysicalExpr>, Self)> {
        let (input, action) = match expr.kind() {
            Kind::BinaryCast { input } => (input, Action::BinaryCast(expr.result_type().clone())),
            Kind::Convert { input } => (input, Action::Convert(expr.result_type().clone())),
            Kind::Collate { input, target } => (input, Action::Collate(target.clone())),
            Kind::AssignFloating {
                input,
                target,
                overflow,
            } => (input, Action::AssignFloating(target.clone(), *overflow)),
            Kind::AssignCharacter {
                input,
                target,
                overflow,
            } => (input, Action::AssignCharacter(target.clone(), *overflow)),
            Kind::AssignText {
                input,
                target,
                overflow,
            } => (input, Action::AssignText(target.clone(), *overflow)),
            Kind::AssignBinary {
                input,
                max_bytes,
                overflow,
            } => (input, Action::AssignBinary(*max_bytes, *overflow)),
            Kind::ToBinary(input) => (input, Action::ToBinary),
            Kind::ConvertCharset { input, target } => (input, Action::ConvertCharset(*target)),
            Kind::CastInteger {
                input,
                target,
                overflow,
            } => (input, Action::CastInteger(*target, *overflow)),
            Kind::AssignSqlValue { input, target } => {
                (input, Action::AssignSqlValue(target.clone()))
            }
            Kind::AssignDecimal {
                input,
                target,
                overflow,
            } => (input, Action::AssignDecimal(target.clone(), *overflow)),
            _ => return None,
        };
        Some((
            input,
            Self {
                source: input.result_type().clone(),
                action,
            },
        ))
    }

    pub(crate) fn apply(
        &self,
        value: ScalarValue,
        context: &EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let input = &self.source;
        match &self.action {
            Action::BinaryCast(destination) => {
                let source = input.base_type();
                let target = destination.base_type().oid();
                if value.is_null() || source.oid() == target {
                    return Ok(value);
                }
                use sql_types::Oid;
                match (value.view(source)?, target) {
                    (ScalarValueView::Signed { value, .. }, Oid::FLOAT4)
                        if source.oid() == Oid::INT4 =>
                    {
                        Ok(ScalarValue::float(f32::from_bits(value as u32)))
                    }
                    (ScalarValueView::Signed { value, .. }, Oid::FLOAT8)
                        if source.oid() == Oid::INT8 =>
                    {
                        Ok(ScalarValue::double(f64::from_bits(value as u64)))
                    }
                    (ScalarValueView::Float32 { value, .. }, Oid::INT4) => {
                        Ok(ScalarValue::integer(value.to_bits() as i32))
                    }
                    (ScalarValueView::Float64 { value, .. }, Oid::INT8) => {
                        Ok(ScalarValue::bigint(value.to_bits() as i64))
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            Action::Convert(destination)
                if destination.record_fields() == Some(&[]) && input.record_fields().is_some() =>
            {
                Ok(value.with_record_type(input)?)
            }
            Action::Convert(destination) => Ok(conversion::convert_value(
                &context.functions,
                value,
                input,
                destination,
            )?),
            Action::Collate(target) => {
                if !value.is_null() && input.text_collation() != target.text_collation() {
                    return Err(Error::TypeMismatch);
                }
                value.validate_type(target)?;
                Ok(value)
            }
            Action::AssignFloating(target, overflow) => {
                assign_floating(value.view(input)?, target, *overflow)
            }
            Action::AssignCharacter(target, overflow) => match value.view(input)? {
                ScalarValueView::Null(_) => Ok(value),
                ScalarValueView::Text { collation, .. }
                    if target
                        .text_collation()
                        .is_some_and(|r| r.charset() == collation.charset()) =>
                {
                    assign_character(value.into_bytes()?, target, *overflow)
                }
                _ => Err(Error::TypeMismatch),
            },
            Action::AssignText(target, overflow) => match value.view(input)? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                value @ ScalarValueView::Text { collation, .. }
                    if target
                        .text_collation()
                        .is_some_and(|r| r.charset() == collation.charset()) =>
                {
                    assign_text(value, target, *overflow)
                }
                _ => Err(Error::TypeMismatch),
            },
            Action::AssignBinary(max_bytes, overflow) => match value.view(input)? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                ScalarValueView::Binary { bytes, .. } if bytes.len() <= *max_bytes as usize => {
                    Ok(ScalarValue::binary(bytes.into()))
                }
                ScalarValueView::Binary { .. } if *overflow == OverflowPolicy::Error => {
                    Err(Error::ValueTooLong)
                }
                ScalarValueView::Binary { bytes, .. } => Ok(ScalarValue::binary(Arc::from(
                    &bytes[..*max_bytes as usize],
                ))),
                _ => Err(Error::TypeMismatch),
            },
            Action::ToBinary => match value.view(input)? {
                ScalarValueView::Null(_)
                | ScalarValueView::Binary { .. }
                | ScalarValueView::Text { .. } => Ok(value),
                ScalarValueView::Signed { value, .. } => Ok(ScalarValue::binary(Arc::from(
                    value.to_string().into_bytes(),
                ))),
                ScalarValueView::Decimal { value, .. } => Ok(ScalarValue::binary(Arc::from(
                    value.to_sql_text().into_bytes(),
                ))),
                _ => Err(Error::TypeMismatch),
            },
            Action::ConvertCharset(target) => convert_charset(value, input, *target, *context),
            Action::CastInteger(target, overflow) => {
                cast_integer(*target, value.view(input)?, *overflow)
            }
            Action::AssignSqlValue(target) => assignment::apply(value, input, target, context),
            Action::AssignDecimal(target, overflow) => {
                let mode = match overflow {
                    OverflowPolicy::Error => values::decimal::AssignmentMode::Strict,
                    OverflowPolicy::Clamp => values::decimal::AssignmentMode::Clamp,
                };
                if mode == values::decimal::AssignmentMode::Strict
                    && target.numeric_spec().is_some()
                {
                    return Ok(conversion::convert_value(
                        &context.functions,
                        value,
                        input,
                        target,
                    )?);
                }
                let view = value.view(input)?;
                let source = match view {
                    ScalarValueView::Null(_) => None,
                    ScalarValueView::Text { .. }
                    | ScalarValueView::Float32 { .. }
                    | ScalarValueView::Float64 { .. }
                        if target.is_dynamic_numeric() =>
                    {
                        return Ok(conversion::convert_value(
                            &context.functions,
                            value,
                            input,
                            target,
                        )?);
                    }
                    ScalarValueView::Float32 { .. } | ScalarValueView::Float64 { .. } => {
                        return values::decimal::assign_floating_decimal(
                            view.to_double()?,
                            target,
                            mode,
                        )
                        .map_err(Error::Decimal)
                        .and_then(|value| Ok(ScalarValue::decimal_with_type(target, value)?));
                    }
                    _ => Some(decimal_operand(view)?),
                };
                let context = values::decimal::AssignmentContext {
                    mode,
                    warn_on_truncation: false,
                };
                let assignment =
                    values::decimal::assign_decimal(source.as_deref(), target, context);
                match assignment.value.map_err(Error::Decimal)? {
                    Some(value) => Ok(ScalarValue::decimal_with_type(target, value)?),
                    None => Ok(ScalarValue::NULL),
                }
            }
        }
    }
}
