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

//! Evaluate expressions using the current row, execution services and call arguments.

use crate::{state::ProjectionMemo, SetRows};
use super::{
    diagnostic_value, postgres, record,
    with_standalone_context, program::{Frame, InputValue, Operand, Program}, Error, EvalContext, FunctionAssertion,
    FunctionNotice, InputSlot, PhysicalExpr, PhysicalExprKind, PreparedComparison,
    Warning,
};
use charset::{EncodingError, TextCollation};
use sql_function::{conversion, FunctionContext};
use sql_types::{postgres::{routines::SessionFunction, Comparison, NoticeArgument}, IntegerWidth, Oid, SqlType};
use std::{borrow::Cow, cmp::Ordering, sync::Arc};
use values::{Decimal, OverflowPolicy, RowAccess, ScalarValue, ScalarValueView, Truth};

pub(super) fn compare_with_collation(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    if let (Some(a), Some(b)) = (postgres::jsonb_bytes(left), postgres::jsonb_bytes(right)) {
        return json::postgres::compare(
            std::str::from_utf8(a).map_err(|_| Error::InvalidText)?,
            std::str::from_utf8(b).map_err(|_| Error::InvalidText)?,
        ).map_err(|_| Error::InvalidText);
    }
    Ok(match collation {
        Some(rule) => left.compare_text(right, rule)?,
        None => left.compare(right)?,
    })
}

pub(super) fn compare_choice(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    use ScalarValueView::{Decimal as DecimalValue, Float32, Float64, Signed};
    Ok(match (left, right) {
        (Float32 { .. } | Float64 { .. }, _) | (_, Float32 { .. } | Float64 { .. }) => {
            ScalarValueView::float64(left.to_double()?)
                .compare(ScalarValueView::float64(right.to_double()?))?
        }
        (Signed { value, .. }, DecimalValue { value: decimal, .. }) => {
            Decimal::from_integer(i128::from(value)).compare(decimal)
        }
        (DecimalValue { .. }, Signed { .. }) => compare_choice(right, left, collation)?.reverse(),
        _ => compare_with_collation(left, right, collation)?,
    })
}

pub(super) fn cast_integer(
    target: IntegerWidth,
    value: ScalarValueView<'_>,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    Ok(conversion::cast_integer(target, value, overflow)?)
}

pub(super) fn decimal_operand(value: ScalarValueView<'_>) -> Result<std::borrow::Cow<'_, Decimal>, Error> {
    use std::borrow::Cow;
    match value {
        ScalarValueView::Decimal { value, .. } => Ok(Cow::Borrowed(value)),
        ScalarValueView::Signed { value, .. } => {
            Ok(Cow::Owned(Decimal::from_integer(i128::from(value))))
        }
        _ => Err(Error::TypeMismatch),
    }
}

impl PreparedComparison {
    #[inline]
    pub(super) fn test(
        &self,
        left: &ScalarValue,
        right: &ScalarValue,
        left_type: &SqlType,
        right_type: &SqlType,
        context: &EvalContext<'_>,
    ) -> Result<Truth, Error> {
        match self {
            Self::UserComparison(oid) => Ok(context.functions.services.call(
                SessionFunction::UserComparison { procedure: *oid, operator: None },
                &[left.clone(), right.clone()],
            )?.truth()?),
            Self::Catalog(function) => Ok(function.invoke_binary(left, right, &context.functions)?.truth()?),
            Self::Native(operation, collation) => {
                if left.is_null() || right.is_null() {
                    return Ok(if *operation == Comparison::NullSafeEq {
                        Truth::from(left.is_null() && right.is_null())
                    } else {
                        Truth::Unknown
                    });
                }
                let ordering = if let Some(fields) = left_type.record_fields() {
                    record::anonymous_order(left.as_bytes()?.ok_or(Error::TypeMismatch)?,
                        right.as_bytes()?.ok_or(Error::TypeMismatch)?, fields)?
                } else if left_type.is_composite() && right_type.is_composite() {
                    let types = context.functions.services.composite_types(left_type.oid())?;
                    record::field_order(left.as_bytes()?.ok_or(Error::TypeMismatch)?,
                        right.as_bytes()?.ok_or(Error::TypeMismatch)?, types.iter())?
                } else {
                    compare_choice(left.view(left_type)?, right.view(right_type)?, *collation)?
                };
                Ok(Truth::from(operation.test(ordering)))
            }
        }
    }
}

fn checked_floating_range(
    value: f64,
    min: f64,
    max: f64,
    overflow: OverflowPolicy,
) -> Result<f64, Error> {
    if value < min || value > max {
        if overflow == OverflowPolicy::Error {
            return Err(Error::FloatOutOfRange);
        }
        Ok(value.clamp(min, max))
    } else {
        Ok(value)
    }
}

pub(super) fn assign_floating(
    value: ScalarValueView<'_>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let number = value.to_double()?;
    let single = target.oid() == Oid::FLOAT4;
    let max = if single {
        f64::from(f32::MAX)
    } else {
        f64::MAX
    };
    // An infinite source already has a valid IEEE representation. Only a
    // finite input that exceeds the destination range is an overflow.
    let nonfinite = match value {
        ScalarValueView::Float32 { value, .. } => !value.is_finite(),
        ScalarValueView::Float64 { value, .. } => !value.is_finite(),
        ScalarValueView::Decimal { value, .. } => !value.is_finite(),
        _ => false,
    };
    let number = if nonfinite { number } else {
        checked_floating_range(number, -max, max, overflow)?
    };
    let result = if single {
        ScalarValue::float(number as f32)
    } else {
        ScalarValue::double(number)
    };
    result.validate_type(target)?;
    Ok(result)
}

pub(super) fn assign_character(
    bytes: Arc<[u8]>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let width = target.max_chars().ok_or(Error::TypeMismatch)? as usize;
    let cs = target.text_collation().ok_or(Error::TypeMismatch)?.charset();
    let pad = target.is_char();
    if !pad && bytes.len() <= width {
        return Ok(ScalarValue::bytes(target, bytes)?);
    }
    let (end, chars) = cs.prefix_by_chars(&bytes, width).map_err(|_| Error::TypeMismatch)?;
    if end < bytes.len() && overflow == OverflowPolicy::Error
        && (width == 0 || !cs.trim_end_spaces(&bytes[end..]).is_empty())
    {
        return Err(Error::ValueTooLong);
    }
    let bytes = if pad && chars < width {
        let mut padded = bytes[..end].to_vec();
        cs.append_spaces(&mut padded, width - chars).map_err(|_| Error::StringTooLong)?;
        Arc::from(padded)
    } else if end != bytes.len() {
        Arc::from(&bytes[..end])
    } else {
        bytes
    };
    Ok(ScalarValue::bytes(target, bytes)?)
}

pub(super) fn assign_text(
    value: ScalarValueView<'_>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let cs = target.text_collation().ok_or(Error::TypeMismatch)?.charset();
    let limit = target.max_bytes().ok_or(Error::TypeMismatch)? as usize;
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    if bytes.len() <= limit {
        return Ok(value.into_owned().with_type(target)?);
    }
    let prefix = cs.prefix_by_bytes(bytes, limit).map_err(|_| Error::TypeMismatch)?;
    if overflow == OverflowPolicy::Error && !cs.trim_end_spaces(&bytes[prefix.len()..]).is_empty() {
        return Err(Error::ValueTooLong);
    }
    Ok(ScalarValue::from_bytes(target, prefix)?)
}

/// SQL text is already validated. Binary input has no source encoding and
/// must be interpreted using the encoding requested by CONVERT USING.
pub(super) fn convert_charset(
    value: ScalarValue,
    source_type: &SqlType,
    target: TextCollation,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let charset = target.charset();
    let bytes: Arc<[u8]> = match value.view(source_type)? {
        ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
        ScalarValueView::Signed { value, .. } => Arc::from(value.to_string().into_bytes()),
        ScalarValueView::Decimal { value, .. } => Arc::from(value.to_sql_text().into_bytes()),
        ScalarValueView::Text { collation, bytes, .. } => {
            let src = collation.charset();
            if src == charset {
                if source_type.is_varchar() {
                    return Ok(value);
                }
                value.into_bytes()?
            } else {
                src.convert_to(charset, bytes).map_err(|_| Error::TypeMismatch)?.into()
            }
        }
        ScalarValueView::Binary { .. } => value.into_bytes()?,
        _ => return Err(Error::TypeMismatch),
    };
    match ScalarValue::text(bytes.clone(), target) {
        Ok(value) => Ok(value),
        Err(EncodingError::InvalidInput { valid_up_to }) => {
            if let Some(warn) = context.warning {
                warn(Warning::InvalidEncoding { charset, suffix: &bytes[valid_up_to..] });
            }
            Ok(ScalarValue::NULL)
        }
        Err(_) => Err(Error::TypeMismatch),
    }
}

pub(super) fn text_result(
    value: ScalarValue,
    source_type: &SqlType,
    target: Option<TextCollation>,
) -> Result<ScalarValue, Error> {
    if !value.is_null() && target.is_some_and(|target| {
        !source_type.text_collation().is_some_and(|rule| rule.charset() == target.charset())
    }) {
        return Err(Error::TypeMismatch);
    }
    Ok(value)
}

impl FunctionAssertion {
    pub(super) fn check(&self, inputs: &[ScalarValue], context: EvalContext<'_>) -> Result<(), Error> {
        if self.condition.evaluate_with_context(inputs, context)?.as_i64()? == Some(1) {
            return Ok(());
        }
        let message = self.message.as_ref()
            .map(|msg| msg.evaluate_with_context(inputs, context)).transpose()?;
        let message = match message.as_ref().map(ScalarValue::as_bytes).transpose()?.flatten() {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => "assertion failed".to_owned(),
        };
        Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::ASSERT_FAILURE, message,
        ))))
    }
}

impl FunctionNotice {
    pub fn render(&self, inputs: &[ScalarValue], functions: Option<FunctionContext<'_>>) -> Result<String, Error> {
        let mut text = self.parts[0].clone();
        for (arg, suffix) in self.arguments.iter().zip(&self.parts[1..]) {
            let setting;
            let (value, ty) = match arg {
                NoticeArgument::Input((i, ty)) => (inputs.get(*i).ok_or(Error::MissingInput)?, *ty),
                NoticeArgument::RowJson { input: (i, _), fields } => {
                    let input = inputs.get(*i).ok_or(Error::MissingInput)?;
                    if let Some(bytes) = input.as_bytes()? {
                        text.push_str(&record::json(bytes, fields)?);
                    } else {
                        text.push_str("<NULL>");
                    }
                    text.push_str(suffix);
                    continue;
                }
                NoticeArgument::Setting(key) => {
                    let name = ScalarValue::binary(key.as_bytes().to_vec().into());
                    setting = functions.ok_or(Error::MissingInput)?.services
                        .call(SessionFunction::CurrentSetting, &[name])?;
                    (&setting, Oid::TEXT)
                }
            };
            if value.is_null() {
                text.push_str("<NULL>");
            } else {
                text.push_str(&diagnostic_value(value, ty)?);
            }
            text.push_str(suffix);
        }
        Ok(text)
    }
}

impl PhysicalExpr {
    pub fn evaluate_projection<'a>(
        expressions: &'a [Arc<Self>],
        slots: usize,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
    ) -> Result<Vec<ScalarValue>, Error> {
        let mut values = Vec::with_capacity(expressions.len());
        Self::project(expressions.iter().enumerate().map(|(i, e)| (i, e.as_ref())),
            slots, |slot, ty| input(slot, ty).map(|value| Cow::Owned(value.into_owned())),
            parameters, context, |_, value| { values.push(value); Ok(()) })?;
        Ok(values)
    }

    /// Emit computed output slots in SQL order, sharing the memo only within this row.
    pub fn evaluate_projection_into<'a>(
        expressions: impl Iterator<Item = (usize, &'a Self)>,
        slots: usize,
        input: impl Fn(InputSlot) -> Result<&'a ScalarValue, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
        write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        // Owned rows can contain a per-value descriptor that cannot be
        // reconstructed from a byte view and the column type alone.
        Self::project(expressions, slots, |slot, _| input(slot),
            parameters, context, write)
    }

    fn project<'a, V: InputValue<'a>>(
        expressions: impl Iterator<Item = (usize, &'a Self)>,
        slots: usize,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<V, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let memo = ProjectionMemo::open(slots, &context)?;
        let evaluation = memo.as_ref().map_or(Frame::Local(0), Frame::Projection);
        for (index, expression) in expressions {
            context.check_iteration(index)?;
            write(index, expression.execute(&input, parameters, &context, evaluation)?)?;
        }
        Ok(())
    }

    pub fn evaluate(&self, inputs: &[ScalarValue]) -> Result<ScalarValue, Error> {
        with_standalone_context(|context| self.evaluate_with_context(inputs, context))
    }

    pub fn evaluate_with_context(
        &self,
        inputs: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.evaluate_with_values(inputs, &[], context)
    }

    pub fn evaluate_with_values(&self, inputs: &[ScalarValue], parameters: &[ScalarValue], context: EvalContext<'_>) -> Result<ScalarValue, Error> {
        self.execute(
            &|slot, _| inputs.get(slot.0).ok_or(Error::MissingInput),
            parameters,
            &context,
            Frame::Local(0),
        )
    }

    pub fn evaluate_row(&self, row: &(impl RowAccess + ?Sized)) -> Result<ScalarValue, Error> {
        with_standalone_context(|context| self.evaluate_row_with_parameters(row, &[], context))
    }

    pub fn evaluate_row_with_parameters(
        &self,
        row: &(impl RowAccess + ?Sized),
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.evaluate_with_borrowed_input(
            |slot, declaration| Ok(row.value(slot.0, declaration)?),
            parameters,
            context,
        )
    }

    pub fn evaluate_with_input(
        &self,
        input: impl Fn(InputSlot) -> Result<ScalarValue, Error>,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.execute(&|slot, _| Ok(Cow::Owned(input(slot)?)), parameters, &context, Frame::Local(0))
    }

    pub fn evaluate_with_borrowed_input<'a>(
        &'a self,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'a>,
    ) -> Result<ScalarValue, Error> {
        self.execute(&|slot, declaration| input(slot, declaration).map(|value| Cow::Owned(value.into_owned())), parameters, &context, Frame::Local(0))
    }

    pub fn evaluate_set(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<SetRows, Error> {
        self.evaluate_set_reserved(parameters, context, &mut |_| true)
    }

    pub fn evaluate_set_reserved(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<SetRows, Error> {
        self.set_rows(context.outer.unwrap_or_default(), parameters, context, reserve)
    }

    pub fn evaluate_set_with_values(
        &self,
        inputs: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<SetRows, Error> {
        self.set_rows(inputs, parameters, context, &mut |_| true)
    }

    fn set_rows(
        &self,
        inputs: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<SetRows, Error> {
        let fields: &[(String, sql_types::Oid)] = match self.kind() {
            PhysicalExprKind::SessionCall { fields, .. } => fields,
            _ => &[],
        };
        let result = self.result_type();
        if result.base_type().is_composite() && !self.returns_set() && fields.is_empty()
            && !matches!(self.kind(), PhysicalExprKind::SqlCall { returns_set: true, .. })
        {
            let types = context.functions.services.composite_types(result.base_type().oid())?;
            let value = self.evaluate_with_values(inputs, parameters, context)?;
            let row = record::expand(&value, types)?;
            return Ok(Box::new(std::iter::once(Ok(row.into()))));
        }
        let set = match self.kind() {
            PhysicalExprKind::Call { function, arguments, .. } =>
                function.row_function().map(|function| (function, arguments.as_ref())),
            PhysicalExprKind::SessionCall { function, arguments, .. }
                if function.returns_set() || !fields.is_empty() || !function.output_fields().is_empty()
                    || matches!(function, SessionFunction::JsonPopulate { scan: true, .. }) =>
                Some((*function, arguments.as_slice())),
            _ => None,
        };
        let Some((function, arguments)) = set else {
            let value = self.evaluate_with_values(inputs, parameters, context)?;
            return Ok(Box::new(std::iter::once(Ok(value.into()))));
        };
        let args = arguments
            .iter()
            .map(|a| a.evaluate_with_values(inputs, parameters, context))
            .collect::<Result<Vec<_>, _>>()?;
        if function.strict() && args.iter().any(ScalarValue::is_null) {
            if function.returns_set() {
                return Ok(Box::new(std::iter::empty()));
            }
            let width = fields.len().max(function.output_fields().len());
            let row = vec![ScalarValue::NULL; width];
            return Ok(Box::new(std::iter::once(Ok(row.into()))));
        }
        Ok(context.functions.services.call_set_in(
            function, &args, self.result_type(), sql_function::SetContext { fields, reserve },
        )?)
    }

    pub fn evaluate_without_row(&self, parameters: &[ScalarValue], context: EvalContext<'_>) -> Result<ScalarValue, Error> {
        self.execute(&|_, _| Err::<&ScalarValue, _>(Error::MissingInput), parameters, &context, Frame::Local(0))
    }

    // Calls over consecutive slots can borrow their arguments from the caller.
    // Longer calls still need the normal periodic cancellation checks.
    pub(super) fn parameter_range(arguments: &[Arc<Self>]) -> Option<std::ops::Range<usize>> {
        if arguments.len() > EvalContext::CHECK_INTERVAL {
            return None;
        }
        let PhysicalExprKind::Parameter { slot: first } = *arguments.first()?.kind() else {
            return None;
        };
        let end = first.checked_add(arguments.len())?;
        for (offset, argument) in arguments.iter().enumerate() {
            if !matches!(*argument.kind(), PhysicalExprKind::Parameter { slot } if slot == first + offset) {
                return None;
            }
        }
        Some(first..end)
    }

    #[inline]
    pub(super) fn execute<'a, V: InputValue<'a>>(
        &'a self,
        input: &impl Fn(InputSlot, &'a SqlType) -> Result<V, Error>,
        parameters: &'a [ScalarValue],
        context: &EvalContext<'a>,
        frame: Frame<'_>,
    ) -> Result<ScalarValue, Error> {
        let program = self.program().as_ref();
        if !matches!(program, Program::Load(_)) {
            context.check_iteration(0)?;
        }
        // Keep the row accessor at the point of use. The compiler can
        // decide independently whether to inline the program dispatch.
        let read = {
            #[inline(always)]
            |source: &'a Operand| match source {
                Operand::Input(slot, ty) => input(*slot, ty),
                Operand::Outer(slot) => context.outer.and_then(|row| row.get(slot.0))
                    .map(V::borrowed).ok_or(Error::MissingInput),
                Operand::Literal(value) => Ok(V::borrowed(value)),
                Operand::Parameter(param) => parameters.get(param.slot).map(V::borrowed).ok_or(Error::MissingInput),
            }
        };
        program.run(read, parameters, context, frame)
    }
}

pub fn matches_filter(
    filter: &[Arc<PhysicalExpr>],
    row: &(impl RowAccess + ?Sized),
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
) -> Result<bool, Error> {
    for expression in filter {
        if expression.evaluate_row_with_parameters(row, parameters, context)?.truth()? != Truth::True {
            return Ok(false);
        }
    }
    Ok(true)
}
