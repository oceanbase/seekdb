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

use super::{
    assignment, diagnostic, diagnostic_value, json_subscript, postgres, record, subscript,
    with_standalone_context, workspace::Evaluation, Error, EvalContext, FunctionAssertion,
    FunctionNotice, InputSlot, PhysicalExpr, PhysicalExprKind, PreparedComparison,
    PreparedSubjectComparison, Warning,
};
use charset::{EncodingError, TextCollation};
use crate::sql_json::JsonRows;
use sql_function::{conversion, FunctionContext};
use sql_types::{postgres::{routines::SessionFunction, Comparison, NoticeArgument}, IntegerWidth, Oid, SqlType};
use std::{cmp::Ordering, sync::Arc};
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

fn decimal_operand(value: ScalarValueView<'_>) -> Result<std::borrow::Cow<'_, Decimal>, Error> {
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
    fn test(&self, left: &ScalarValue, right: ScalarValue, left_type: &SqlType, right_type: &SqlType, context: EvalContext<'_>) -> Result<Truth, Error> {
        match self {
            Self::UserComparison(oid) => Ok(context.functions.services
                .call(SessionFunction::UserComparison { procedure: *oid, operator: None }, &[left.clone(), right])?.truth()?),
            Self::Catalog(function) => Ok(function.invoke(&[left.clone(), right], &context.functions)?.truth()?),
            Self::Native(operation, collation) => {
                if left.is_null() || right.is_null() {
                    return Ok(if *operation == Comparison::NullSafeEq {
                        Truth::from(left.is_null() && right.is_null())
                    } else {
                        Truth::Unknown
                    });
                }
                let ordering = if left_type.oid() == Oid::JSONB && right_type.oid() == Oid::JSONB {
                    left.compare_jsonb(&right)?.cmp(&0)
                } else if let Some(fields) = left_type.record_fields() {
                    record::anonymous_order(
                        left.as_bytes()?.ok_or(Error::TypeMismatch)?,
                        right.as_bytes()?.ok_or(Error::TypeMismatch)?,
                        fields,
                        left.nested_records(),
                        right.nested_records(),
                    )?
                } else if left_type.is_composite() && right_type.is_composite() {
                    let types = context.functions.services.composite_types(left_type.oid())?;
                    if left_type.oid() != right_type.oid() {
                        let other = context
                            .functions
                            .services
                            .composite_types(right_type.oid())?;
                        if let Some(report) =
                            sql_function::record_mismatch(types.iter(), other.iter(), &|oid| {
                                Ok::<_, Error>(oid.display_name().to_string())
                            })?
                        {
                            return Err(Error::Function(Box::new(report)));
                        }
                    }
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

impl PreparedSubjectComparison {
    fn test(
        &self,
        left: &ScalarValue,
        right: impl FnOnce() -> Result<ScalarValue, Error>,
        left_type: &SqlType,
        right_type: &SqlType,
        context: EvalContext<'_>,
    ) -> Result<Truth, Error> {
        let Some(cast) = &self.cast else {
            return self.comparison.test(left, right()?, left_type, right_type, context);
        };
        let converted = match &cast.function {
            Some(function) => function.invoke(std::slice::from_ref(left), &context.functions)?,
            None => conversion::convert_value(&context.functions, left.clone(), left_type, &cast.target)?,
        };
        self.comparison.test(&converted, right()?, &cast.target, right_type, context)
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

fn assign_floating(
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
fn convert_charset(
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

fn text_result(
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
    fn check(&self, inputs: &[ScalarValue], context: EvalContext<'_>) -> Result<(), Error> {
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

pub(super) type ProjectionMemo = std::cell::RefCell<Vec<Option<ScalarValue>>>;

pub(super) enum EvalValue<'a> {
    Borrowed(ScalarValueView<'a>),
    Shared(&'a ScalarValue, &'a SqlType),
    Owned(ScalarValue, &'a SqlType),
}

impl EvalValue<'_> {
    pub(super) fn view(&self) -> Result<ScalarValueView<'_>, Error> {
        Ok(match self {
            Self::Borrowed(value) => *value,
            Self::Shared(value, declaration) => value.view(declaration)?,
            Self::Owned(value, declaration) => value.view(declaration)?,
        })
    }

    pub(super) fn nested_records(&self) -> &[values::record::FieldDescriptor] {
        match self {
            Self::Borrowed(_) => &[],
            Self::Shared(value, _) => value.nested_records(),
            Self::Owned(value, _) => value.nested_records(),
        }
    }

    pub(super) fn check_record_output(&self) -> Result<(), Error> {
        match self {
            Self::Borrowed(_) => {}
            Self::Shared(value, _) => value.check_record_output()?,
            Self::Owned(value, _) => value.check_record_output()?,
        }
        Ok(())
    }

    fn record_array_key(&self) -> Result<(&ScalarValue, &[SqlType]), Error> {
        let value = match self {
            Self::Owned(value, _) => Some(value),
            Self::Shared(value, _) => Some(*value),
            Self::Borrowed(_) => None,
        };
        value.and_then(|v| Some((v, v.record_array_types()?))).ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "record array comparison requires element descriptors",
            )))
        })
    }

    fn into_owned(self) -> ScalarValue {
        match self {
            Self::Borrowed(value) => value.into_owned(),
            Self::Shared(value, _) => value.clone(),
            Self::Owned(value, _) => value,
        }
    }
}

impl PhysicalExpr {
    pub fn evaluate_projection<'a>(
        expressions: &'a [Arc<Self>],
        slots: usize,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<Vec<ScalarValue>, Error> {
        let mut values = Vec::with_capacity(expressions.len());
        Self::project(expressions.iter().enumerate().map(|(i, e)| (i, e.as_ref())),
            slots, |slot, ty| input(slot, ty).map(EvalValue::Borrowed),
            parameters, context, |_, value| { values.push(value); Ok(()) })?;
        Ok(values)
    }

    /// Emit computed output slots in SQL order, sharing the memo only within this row.
    pub fn evaluate_projection_into<'a>(
        expressions: impl Iterator<Item = (usize, &'a Self)>,
        slots: usize,
        input: impl Fn(InputSlot) -> Result<&'a ScalarValue, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        // Owned rows can contain a per-value descriptor that cannot be
        // reconstructed from a byte view and the column type alone.
        Self::project(expressions, slots, |slot, ty| Ok(EvalValue::Shared(input(slot)?, ty)),
            parameters, context, write)
    }

    fn project<'a>(
        expressions: impl Iterator<Item = (usize, &'a Self)>,
        slots: usize,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let memo = (slots != 0).then(|| std::cell::RefCell::new(vec![None; slots]));
        let evaluation = memo.as_ref().map_or(Evaluation::Standalone, Evaluation::Projection);
        for (index, expression) in expressions {
            context.check_iteration(index)?;
            write(index, expression.eval(&input, parameters, context, evaluation)?)?;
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
        self.eval(
            &|slot, declaration| {
                let value = inputs.get(slot.0).ok_or(Error::MissingInput)?;
                Ok(EvalValue::Shared(value, declaration))
            },
            parameters,
            context,
            Evaluation::Standalone,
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
        self.eval(&|slot, declaration| Ok(EvalValue::Owned(input(slot)?, declaration)), parameters, context, Evaluation::Standalone)
    }

    pub fn evaluate_with_borrowed_input<'a>(
        &'a self,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.eval(&|slot, declaration| input(slot, declaration).map(EvalValue::Borrowed), parameters, context, Evaluation::Standalone)
    }

    pub fn evaluate_set(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<SetRows, Error> {
        self.set_rows(context.outer.unwrap_or_default(), parameters, context, &mut |_| true)
    }

    pub fn open_set(
        &self,
        inputs: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<SetCursor, Error> {
        if let Some(rows) = self.stream_json_rows(inputs, parameters, context, reserve)? {
            return Ok(SetCursor(Some(CursorRows::Json(Box::new(rows)))));
        }
        Ok(SetCursor::from_rows(self.set_rows(inputs, parameters, context, reserve)?))
    }

    fn set_rows(
        &self,
        inputs: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<SetRows, Error> {
        // Some column policies require checking all rows before exposing
        // any result. Owned iterator callers also finish within this context.
        if let Some(mut cursor) = self.open_json_table(parameters, context)? {
            let mut rows = Vec::new();
            cursor.visit_rows(std::num::NonZeroUsize::MAX, parameters, context, &mut |row| {
                let bytes = size_of_val(row)
                    + row.iter().map(ScalarValue::retained_payload_bytes).sum::<usize>();
                if !reserve(bytes) { return Err(Error::SpillMemory); }
                rows.push(row.to_vec());
                Ok(())
            })?;
            return Ok(Box::new(rows.into_iter().map(Ok)));
        }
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
            return Ok(Box::new(std::iter::once(Ok(row))));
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
            let row = if let Some(fields) = result.record_fields() {
                let types = fields.iter().map(|(_, ty)| ty.clone()).collect();
                record::expand(&value, types)?
            } else {
                vec![value]
            };
            return Ok(Box::new(std::iter::once(Ok(row))));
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
            return Ok(Box::new(std::iter::once(Ok(row))));
        }
        let set = sql_function::SetContext {
            fields,
            argument_type: &|index| arguments[index].result_type().base_type().oid(),
            reserve,
        };
        let rows = context.functions.services.call_set_in(function, &args, self.result_type(), set)?;
        Ok(Box::new(rows.map(|row| row.map_err(Error::from))))
    }

    pub fn evaluate_without_row(&self, parameters: &[ScalarValue], context: EvalContext<'_>) -> Result<ScalarValue, Error> {
        self.eval(&|_, _| Err(Error::MissingInput), parameters, context, Evaluation::Standalone)
    }

    fn operand<'a>(
        &'a self,
        input: &dyn Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        evaluation: Evaluation<'_>,
    ) -> Result<EvalValue<'a>, Error> {
        match self.kind() {
            PhysicalExprKind::Input(slot) => {
                let value = input(*slot, self.result_type())?;
                let ty = self.result_type().base_type();
                if ty.is_composite() || ty.record_element().is_some() {
                    if let Some(bytes) = value.view()?.as_bytes()? {
                        record::check_stored(bytes)?;
                    }
                }
                Ok(value)
            }
            PhysicalExprKind::Parameter { slot } => {
                let value = parameters.get(*slot).ok_or(Error::MissingInput)?;
                Ok(EvalValue::Shared(value, self.result_type()))
            }
            PhysicalExprKind::Constant(value) => Ok(EvalValue::Shared(value, self.result_type())),
            _ => Ok(EvalValue::Owned(self.eval(input, parameters, context, evaluation)?, self.result_type())),
        }
    }

    pub(super) fn eval<'a>(
        &'a self,
        input: &dyn Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        evaluation: Evaluation<'_>,
    ) -> Result<ScalarValue, Error> {
        let Some((slot, memo)) = self.projection_slot().zip(evaluation.memo()) else {
            return self.eval_kind(input, parameters, context, evaluation);
        };
        if let Some(value) = memo.borrow().get(slot).ok_or(Error::InvalidRow)?.as_ref() {
            return Ok(value.clone());
        }
        let value = self.eval_kind(input, parameters, context, evaluation)?;
        memo.borrow_mut()[slot] = Some(value.clone());
        Ok(value)
    }

    fn eval_kind<'a>(
        &'a self,
        input: &dyn Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        evaluation: Evaluation<'_>,
    ) -> Result<ScalarValue, Error> {
        let child = |expr: &'a Arc<Self>| -> Result<ScalarValue, Error> {
            let value = expr.eval(input, parameters, context, evaluation)?;
            let ty = expr.result_type().base_type();
            if ty.is_composite() || ty.record_element().is_some() {
                if let Some(bytes) = value.as_bytes()? {
                    record::check_stored(bytes)?;
                }
            }
            Ok(value)
        };
        let operand = |expr: &'a Arc<Self>| expr.operand(input, parameters, context, evaluation);
        let kind = self.kind();
        match kind {
            PhysicalExprKind::OuterInput(slot) => context.outer.and_then(|row| row.get(slot.0))
                .cloned().ok_or(Error::MissingInput),
            PhysicalExprKind::Input(_) | PhysicalExprKind::Parameter { .. } | PhysicalExprKind::Constant(_) =>
                Ok(self.operand(input, parameters, context, evaluation)?.into_owned()),
            PhysicalExprKind::InvalidAttribute { number, current } => {
                use sql_error::{Diagnostic, SqlState};
                let diagnostic = if let Some(actual) = current {
                    let mut report = Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        format!("attribute {number} of type record has wrong type"));
                    report.detail = Some(format!("Table has type {}, but query expects {}.",
                        actual.display_name(), self.result_type().oid().display_name()));
                    report
                } else {
                    Diagnostic::error(SqlState::UNDEFINED_COLUMN,
                        format!("attribute {number} of type record has been dropped"))
                };
                Err(Error::Function(Box::new(diagnostic)))
            }
            PhysicalExprKind::Like { input, pattern, escape, binary, collation, insensitive } => {
                let (input, pattern, escape) = (child(input)?, child(pattern)?, child(escape)?);
                Ok(sql_function::match_like(&input, &pattern, &escape, *binary, *insensitive, *collation)?)
            }
            PhysicalExprKind::ArrayComparison { input, array, function, all } => {
                let mut arguments = [child(input)?, ScalarValue::NULL];
                let enum_type = array.result_type().enum_element().map(SqlType::base_type);
                let element_type = array.result_type().array_storage_element();
                let record = element_type.is_none() && array.result_type().record_element().is_some();
                let array = child(array)?;
                let Some(bytes) = array.as_bytes()? else { return Ok(ScalarValue::NULL) };
                let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
                let array = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY).ok_or(Error::InvalidText)?;
                let mut result = Truth::from(*all);
                for (index, element) in array.elements.into_iter().enumerate() {
                    context.check_iteration(index)?;
                    arguments[1] = match (enum_type, element) {
                        (_, None) => ScalarValue::NULL,
                        (None, Some(text)) if record => postgres::text(text),
                        (None, Some(text)) => match element_type.ok_or(Error::InvalidProgram)? {
                            Oid::TEXT => postgres::text(text),
                            ty => postgres::array_element(&text, ty)?,
                        },
                        (Some(ty), Some(id)) => ScalarValue::named_enum(ty,
                            Oid(id.parse().map_err(|_| Error::InvalidText)?))?,
                    };
                    let matched = function.invoke(&arguments, &context.functions)?.truth()?;
                    if matched == Truth::Unknown {
                        result = Truth::Unknown;
                    } else if matched != Truth::from(*all) {
                        return Ok(matched.into());
                    }
                }
                Ok(result.into())
            }
            PhysicalExprKind::SqlCall { arguments, body, strict, assertions, notices, function, plpgsql, .. } =>
                evaluation.invoke(arguments, child, context, |inputs| {
                    if *strict && inputs.iter().any(|v| v.is_null()) {
                        return Ok(ScalarValue::NULL);
                    }
                    for check in assertions {
                        check.check(inputs, context)?;
                    }
                    if let Some(emit) = context.notice {
                        for notice in notices {
                            emit(notice.render(inputs, Some(context.functions))?);
                        }
                    }
                    body.evaluate_with_context(inputs, context).map_err(|error| {
                        if !*plpgsql || matches!(error, Error::Interrupted(_)) { return error; }
                        let Some(site) = context.functions.services.pl_return_context(*function)
                            else { return error };
                        let mut report = diagnostic::diagnostic(error);
                        report.context = Some(match report.context {
                            Some(inner) => format!("{inner}\n{site}"),
                            None => site,
                        });
                        Error::Function(Box::new(report))
                    })
                }),
            PhysicalExprKind::SessionCall { function:SessionFunction::SqlJson(opt), arguments, .. } =>
                crate::sql_json::scalar(*opt, arguments, self.result_type(), context, &child),
            PhysicalExprKind::SessionCall { function, arguments, .. } =>
                evaluation.invoke(arguments, child, context, |values| {
                    if function.strict() && values.iter().any(ScalarValue::is_null) {
                        return Ok(ScalarValue::NULL);
                    }
                    Ok(context.functions.services.call_typed(*function, values, self.result_type())?)
                }),
            PhysicalExprKind::Subscript { array, bounds, spec } => {
                let value = child(array)?;
                if value.is_null() { return Ok(ScalarValue::NULL); }
                if array.result_type().base_type().oid() == Oid::JSONB {
                    let [key] = bounds.as_ref() else { return Err(Error::InvalidProgram) };
                    return json_subscript::read(&value, &child(key)?);
                }
                let mut keys = Vec::with_capacity(bounds.len());
                for bound in bounds {
                    let Some(index) = child(bound)?.as_i64()? else { return Ok(ScalarValue::NULL); };
                    keys.push(index);
                }
                let ty = array.result_type().base_type().clone();
                let storage = if ty.record_element().is_some() {
                    self.result_type().base_type().builtin().and_then(Oid::array_type).unwrap_or(Oid::TEXT_ARRAY)
                } else { ty.oid() };
                subscript::read(&value, storage, spec, &keys)
            }
            PhysicalExprKind::ArrayAccess { array, key, ty, membership } => {
                let value = child(array)?;
                let item = child(key)?;
                if let Some(element) = array.result_type().base_type().enum_element() {
                    let (Some(raw), Some(n)) = (value.as_bytes()?, item.as_i64()?) else {
                        return Ok(ScalarValue::NULL);
                    };
                    let literal = std::str::from_utf8(raw).map_err(|_| Error::InvalidText)?;
                    let parsed = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY)
                        .ok_or(Error::InvalidText)?;
                    if parsed.dimensions.len() != 1 { return Ok(ScalarValue::NULL); }
                    let Some(id) = n.checked_sub(i64::from(parsed.lower()))
                        .and_then(|offset| usize::try_from(offset).ok())
                        .and_then(|i| parsed.elements.get(i)).and_then(Option::as_ref)
                    else { return Ok(ScalarValue::NULL) };
                    return Ok(ScalarValue::named_enum(element.base_type(), Oid(id.parse().map_err(|_| Error::InvalidText)?))?);
                }
                match (*membership, array.kind()) {
                    (true, PhysicalExprKind::Parameter { slot }) =>
                        context.state.array_membership.lookup(*slot, *ty, &value, &item),
                    // ScalarApply supplies array subplans as additional input
                    // slots. The cache rechecks the type and source bytes on
                    // each invocation, including correlated rescans.
                    (true, PhysicalExprKind::Input(slot)) =>
                        context.state.array_membership.lookup(!slot.0, *ty, &value, &item),
                    _ => postgres::array_access(*ty, &value, &item, *membership),
                }
            }
            PhysicalExprKind::StatementTimestamp { utc, precision } => {
                let timestamp = context.statement_timestamp.ok_or(Error::MissingInput)?;
                let offset=if *utc {0} else {context.functions.services.time_zone().map(|zone|zone.offset_at_utc(timestamp.div_euclid(1_000_000))).transpose()?.unwrap_or(0)};
                let micros=timestamp.checked_add(i64::from(offset)*1_000_000).ok_or(Error::TemporalFieldOverflow)?;
                sql_types::postgres::timestamp::from_unix(micros)
                    .and_then(|n| sql_types::postgres::timestamp::round(n, i32::from(precision.digits())))
                    .map(ScalarValue::bigint).ok_or(Error::TemporalFieldOverflow)
            }
            PhysicalExprKind::MinMax { inputs, greatest, collation } => {
                let prefer = if *greatest { Ordering::Greater } else { Ordering::Less };
                let mut best: Option<EvalValue<'_>> = None;
                for (index, id) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    let current = operand(id)?;
                    let value = current.view()?;
                    if value.is_null() {
                        continue;
                    }
                    if let Some(prior) = &best {
                        let order = if self.result_type().oid() == Oid::RECORD_ARRAY {
                            record::array_order(current.record_array_key()?, prior.record_array_key()?)
                                .map_err(|e| match e {
                                    Error::TypeMismatch => Error::Function(Box::new(sql_error::Diagnostic::error(
                                        sql_error::SqlState::DATATYPE_MISMATCH,
                                        "cannot compare record arrays with incompatible element types",
                                    ))),
                                    other => other,
                                })?
                        } else {
                            compare_choice(value, prior.view()?, *collation)?
                        };
                        if order != prefer {
                            continue;
                        }
                    }
                    best = Some(current);
                }
                Ok(best.map_or(ScalarValue::NULL, EvalValue::into_owned))
            }
            PhysicalExprKind::Field { input, slot, ty } => record::field(child(input)?, *slot, ty.clone()),
            PhysicalExprKind::Array { inputs, element } => {
                if element.is_true_array() {
                    use sql_types::postgres::{Array, ArrayDimension};
                    let mut elements = Vec::new();
                    let mut dimensions = Vec::new();
                    for (i, expr) in inputs.iter().enumerate() {
                        let value = child(expr)?;
                        let bytes = value.as_bytes()?.ok_or(Error::InvalidText)?;
                        let part = Array::parse(std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?, *element)
                            .ok_or(Error::InvalidText)?;
                        if i == 0 {
                            dimensions = part.dimensions;
                        } else if dimensions != part.dimensions {
                            return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                                sql_error::SqlState::ARRAY_SUBSCRIPT_ERROR,
                                "multidimensional arrays must have array expressions with matching dimensions",
                            ))));
                        }
                        elements.extend(part.elements);
                    }
                    if dimensions.len() >= Array::MAX_DIMENSIONS { return Err(Error::ProgramLimit); }
                    if !elements.is_empty() {
                        dimensions.insert(0, ArrayDimension { lower: 1, len: inputs.len() as i32 });
                    }
                    return Ok(postgres::text(Array { dimensions, elements }.to_string()));
                }
                let elements = inputs.iter().map(|expr| {
                    let value = child(expr).map_err(|error| {
                        let base = expr.result_type().base_type();
                        if matches!(error, Error::StringTooLong | Error::ValueTooLong) {
                            if let Some(width) = base.max_chars() {
                                return Error::Function(Box::new(sql_error::Diagnostic::error(
                                    sql_error::SqlState::STRING_DATA_RIGHT_TRUNCATION,
                                    format!("value too long for type {}({width})", base.oid().display_name()),
                                )));
                            }
                        }
                        error
                    })?;
                    if value.is_null() {
                        return Ok(None);
                    }
                    if *element == Oid::ANYENUM {
                        // Enum arrays carry stable member OIDs through storage and comparison.
                        return Ok(Some(value.enum_member().ok_or(Error::TypeMismatch)?.0.to_string()));
                    }
                    postgres::array_item_text(&value, *element).map(Some)
                }).collect::<Result<Vec<_>, _>>()?;
                let target = self.result_type().oid();
                if matches!(target, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
                    if elements.is_empty() || elements.iter().any(Option::is_none) {
                        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                            sql_error::SqlState::DATATYPE_MISMATCH,
                            format!("array is not a valid {}", target.name()),
                        ))));
                    }
                    return Ok(postgres::text(elements.into_iter().flatten().collect::<Vec<_>>().join(" ")));
                }
                let text = sql_types::postgres::Array::vector(1, elements).to_string();
                if target == Oid::RECORD_ARRAY {
                    let layouts = inputs.iter().map(|expr| expr.result_type().clone()).collect();
                    return Ok(ScalarValue::record_array(text.into_bytes().into(), layouts));
                }
                Ok(postgres::text(text))
            }
            PhysicalExprKind::Range { inputs } => {
                let arguments = inputs.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                let (lo, hi, bounds) = match arguments.as_slice() {
                    [] => return Ok(postgres::text("empty".into())),
                    [lo, hi] => (lo, hi, &b"[)"[..]),
                    [lo, hi, flags] => (lo, hi, flags.as_bytes()?.ok_or(Error::InvalidText)?),
                    _ => return Err(Error::InvalidText),
                };
                // Query execution can check a domain before constructing even an
                // empty range. Standalone row programs use the relation's checks.
                if let Some(domain) = self.result_type().range_subtype().filter(|id| *id != Oid::INT4) {
                    let function = sql_types::postgres::routines::SessionFunction::DomainInput(domain, None);
                    for value in [lo, hi] {
                        context.functions.services.session_value(function, std::slice::from_ref(value)).transpose()?;
                    }
                }
                let text = sql_types::postgres::make_integer_range(lo.as_i64()?, hi.as_i64()?, bounds)
                    .map_err(|message| Error::Function(Box::new(sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_PARAMETER_VALUE, message))))?;
                Ok(postgres::text(text))
            }
            PhysicalExprKind::Record { inputs, types } => record::construct(
                inputs.iter().map(child).collect::<Result<Vec<_>, _>>()?,
                types,
            ),
            PhysicalExprKind::Call { function, arguments, site, .. } => match evaluation {
                Evaluation::Bound(workspace) => workspace.invoke(arguments, child, context,
                    |values| Ok(function.invoke(values, &context.functions)?)),
                _ => context.state.invoke(*site, function, arguments, child, context),
            },
            PhysicalExprKind::NativeCompare(operation, collation, left, right) => {
                if let (PhysicalExprKind::Record { inputs: a, .. }, PhysicalExprKind::Record { inputs: b, .. }) =
                    (left.kind(), right.kind())
                {
                    if left.result_type().record_fields().is_some() && right.result_type().record_fields().is_some() {
                        return record::compare(*operation, a, b, operand);
                    }
                    // Named composites compare fields by value, with two
                    // null fields considered equal (unlike anonymous ROW).
                    if left.result_type().is_composite() && left.result_type() == right.result_type()
                        && matches!(operation, Comparison::Eq | Comparison::Ne)
                    {
                        let equal = record::compare(Comparison::NullSafeEq, a, b, operand)?;
                        return Ok(ScalarValue::boolean((equal.truth()? == Truth::True) == (*operation == Comparison::Eq)));
                    }
                }
                let comparison = PreparedComparison::Native(*operation, *collation);
                let value = child(left)?;
                if value.is_null() && *operation != Comparison::NullSafeEq {
                    return Ok(ScalarValue::NULL);
                }
                Ok(comparison.test(&value, child(right)?, left.result_type(), right.result_type(), context)?.into())
            }
            PhysicalExprKind::NullIf(comparison, left, right) => {
                let value = child(left)?;
                // Both operands run, but even a non-strict equality operator
                // must not be called when either operand is NULL.
                let other = child(right)?;
                if value.is_null() || other.is_null() { return Ok(value); }
                let equal = comparison.test(&value, other, left.result_type(), right.result_type(), context)?;
                Ok(if equal == Truth::True { ScalarValue::NULL } else { value })
            }
            PhysicalExprKind::And(children) | PhysicalExprKind::Or(children) => {
                let conjunction = matches!(kind, PhysicalExprKind::And(_));
                let decisive = Truth::from(!conjunction);
                let mut unknown = false;
                for (index, id) in children.iter().enumerate() {
                    context.check_iteration(index)?;
                    match operand(id)?.view()?.truth()? {
                        value if value == decisive => return Ok(value.into()),
                        Truth::Unknown => unknown = true,
                        _ => {}
                    }
                }
                Ok(if unknown {
                    Truth::Unknown
                } else {
                    Truth::from(conjunction)
                }
                .into())
            }
            PhysicalExprKind::Xor(children) => {
                let mut parity = false;
                for (index, id) in children.iter().enumerate() {
                    context.check_iteration(index)?;
                    match operand(id)?.view()?.truth()? {
                        Truth::Unknown => return Ok(Truth::Unknown.into()),
                        Truth::True => parity = !parity,
                        Truth::False => {}
                    }
                }
                Ok(Truth::from(parity).into())
            }
            PhysicalExprKind::Not(id) => Ok(operand(id)?.view()?.truth()?.negated().into()),
            PhysicalExprKind::Truth(id) => Ok(operand(id)?.view()?.truth()?.into()),
            PhysicalExprKind::IsNull(id) => Ok(Truth::from(operand(id)?.view()?.is_null()).into()),
            PhysicalExprKind::IsNotNull(id) => Ok(Truth::from(!operand(id)?.view()?.is_null()).into()),
            PhysicalExprKind::RecordNull { input, negated, row_width } => {
                let value = operand(input)?;
                Ok(Truth::from(record::null_test(value.view()?.as_bytes()?, *negated, *row_width)?).into())
            }
            PhysicalExprKind::IsTruth { input, expected, negated } => {
                let matches = operand(input)?.view()?.truth()? == *expected;
                Ok(Truth::from(matches ^ *negated).into())
            }
            PhysicalExprKind::Between {
                operators,
                input,
                lower,
                upper,
                negated,
            } => {
                let value = child(input)?;
                let compare = |index: usize, bound: &'a Arc<Self>| {
                    operators[index].test(&value, || child(bound), input.result_type(), bound.result_type(), context)
                };
                // BETWEEN uses >= AND <=, NOT BETWEEN uses < OR >. NULL is
                // undecided until the other bound has been evaluated.
                let decisive = Truth::from(*negated);
                let first = compare(0, lower)?;
                if first == decisive {
                    return Ok(first.into());
                }
                let second = compare(1, upper)?;
                Ok(if second == decisive || first != Truth::Unknown {
                    second
                } else {
                    Truth::Unknown
                }.into())
            }
            PhysicalExprKind::In { index, evaluate_list, operator, input, members, all } => {
                let value = child(input)?;
                // A multi-value CASE branch uses IN. The comparisons can stop
                // early, but each expression forming the array runs exactly once.
                let mut evaluated = if *evaluate_list {
                    let mut values = Vec::with_capacity(members.len());
                    for (offset, member) in members.iter().enumerate() {
                        context.check_iteration(offset)?;
                        values.push(child(member)?);
                    }
                    Some(values.into_iter())
                } else {
                    None
                };
                // User operators need not be strict. Let the resolved
                // function decide which null arguments it accepts.
                if value.is_null() && !matches!(operator, PreparedComparison::UserComparison(_)) {
                    return Ok(Truth::Unknown.into());
                }
                // A non-strict equality can match a null subject to any key.
                // For other subjects probe one bucket, then the null key.
                let probe = match index {
                    Some(table) if !value.is_null() => {
                        let word = i32::try_from(value.as_i64()?.ok_or(Error::TypeMismatch)?)
                            .map_err(|_| Error::TypeMismatch)?;
                        let hash = sql_types::postgres::hash_int4(word);
                        Some((table.buckets.get(&hash), table.null))
                    }
                    _ => None,
                };
                let linear = if probe.is_none() { 0..members.len() } else { 0..0 };
                let (bucket, null) = probe.unwrap_or_default();
                let candidates = linear.chain(bucket.into_iter().flatten().copied()).chain(null);
                let mut result = Truth::from(*all);
                for (step, offset) in candidates.enumerate() {
                    context.check_iteration(step)?;
                    let member = &members[offset];
                    let item = match &mut evaluated {
                        Some(items) => items.next().ok_or(Error::InvalidProgram)?,
                        None => child(member)?,
                    };
                    let test = |op: &PreparedComparison| op.test(
                        &value, item, input.result_type(), member.result_type(), context);
                    let matched = if let Some(table) = index {
                        let equal = test(&PreparedComparison::UserComparison(table.equality))?;
                        if *all { equal.negated() } else { equal }
                    } else {
                        test(operator)?
                    };
                    if matched == Truth::Unknown {
                        result = Truth::Unknown;
                    } else if matched != Truth::from(*all) {
                        return Ok(matched.into());
                    }
                }
                Ok(result.into())
            }
            PhysicalExprKind::FirstNonNull { inputs, text_type } => {
                for (index, id) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    let value = child(id)?;
                    if !value.is_null() {
                        return text_result(value, id.result_type(), *text_type);
                    }
                }
                Ok(ScalarValue::NULL)
            }
            PhysicalExprKind::BinaryCast { input } => {
                let value = child(input)?;
                let source = input.result_type().base_type();
                let target = self.result_type().base_type().oid();
                if value.is_null() || source.oid() == target {
                    return Ok(value);
                }
                use sql_types::Oid;
                match (value.view(source)?, target) {
                    (ScalarValueView::Signed { value, .. }, Oid::FLOAT4) if source.oid() == Oid::INT4 =>
                        Ok(ScalarValue::float(f32::from_bits(value as u32))),
                    (ScalarValueView::Signed { value, .. }, Oid::FLOAT8) if source.oid() == Oid::INT8 =>
                        Ok(ScalarValue::double(f64::from_bits(value as u64))),
                    (ScalarValueView::Float32 { value, .. }, Oid::INT4) =>
                        Ok(ScalarValue::integer(value.to_bits() as i32)),
                    (ScalarValueView::Float64 { value, .. }, Oid::INT8) =>
                        Ok(ScalarValue::bigint(value.to_bits() as i64)),
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::Convert { input } if self.result_type().record_fields() == Some(&[])
                && input.result_type().record_fields().is_some() =>
                Ok(child(input)?.with_record_type(input.result_type())?),
            PhysicalExprKind::Convert { input } => Ok(conversion::convert_value(
                &context.functions, child(input)?, input.result_type(), self.result_type(),
            )?),
            PhysicalExprKind::Collate { input, target } => {
                let value = child(input)?;
                if !value.is_null() && input.result_type().text_collation() != target.text_collation() {
                    return Err(Error::TypeMismatch);
                }
                value.validate_type(target)?;
                Ok(value)
            }
            PhysicalExprKind::AssignFloating {
                input,
                target,
                overflow,
            } => assign_floating(operand(input)?.view()?, target, *overflow),
            PhysicalExprKind::AssignCharacter { input, target, overflow } => {
                let value = child(input)?;
                match value.view(input.result_type())? {
                    ScalarValueView::Null(_) => Ok(value),
                    ScalarValueView::Text { collation, .. }
                        if target.text_collation().is_some_and(|r| r.charset() == collation.charset()) => {
                        assign_character(value.into_bytes()?, target, *overflow)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::AssignText { input, target, overflow } => match operand(input)?.view()? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                value @ ScalarValueView::Text { collation, .. }
                    if target.text_collation().is_some_and(|r| r.charset() == collation.charset()) =>
                        assign_text(value, target, *overflow),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignBinary {
                input,
                max_bytes,
                overflow,
            } => match operand(input)?.view()? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                ScalarValueView::Binary { bytes, .. } if bytes.len() <= *max_bytes as usize => {
                    Ok(ScalarValue::binary(bytes.into()))
                }
                ScalarValueView::Binary { .. } if *overflow == OverflowPolicy::Error => {
                    Err(Error::ValueTooLong)
                }
                ScalarValueView::Binary { bytes, .. } => {
                    Ok(ScalarValue::binary(Arc::from(&bytes[..*max_bytes as usize])))
                }
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::ToBinary(input) => {
                let value = operand(input)?;
                match value.view()? {
                    ScalarValueView::Null(_) | ScalarValueView::Binary { .. } | ScalarValueView::Text { .. } => {
                        Ok(value.into_owned())
                    }
                    ScalarValueView::Signed { value, .. } => Ok(ScalarValue::binary(Arc::from(
                        value.to_string().into_bytes(),
                    ))),
                    ScalarValueView::Decimal { value, .. } => Ok(ScalarValue::binary(Arc::from(
                        value.to_sql_text().into_bytes(),
                    ))),
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::ConvertCharset { input, target } => {
                convert_charset(child(input)?, input.result_type(), *target, context)
            }
            PhysicalExprKind::CastInteger {
                input,
                target,
                overflow,
            } => cast_integer(*target, operand(input)?.view()?, *overflow),
            PhysicalExprKind::AssignSqlValue { input, target } => {
                assignment::apply(child(input)?, input.result_type(), target, context)
            }
            PhysicalExprKind::AssignDecimal {
                input,
                target,
                overflow,
            } => {
                let value = child(input)?;
                let mode = match overflow {
                    OverflowPolicy::Error => values::decimal::AssignmentMode::Strict,
                    OverflowPolicy::Clamp => values::decimal::AssignmentMode::Clamp,
                };
                if mode == values::decimal::AssignmentMode::Strict && target.numeric_spec().is_some() {
                    return Ok(conversion::convert_value(&context.functions, value, input.result_type(), target)?);
                }
                let view = value.view(input.result_type())?;
                let source = match view {
                    ScalarValueView::Null(_) => None,
                    ScalarValueView::Text { .. } | ScalarValueView::Float32 { .. }
                    | ScalarValueView::Float64 { .. } if target.is_dynamic_numeric() => {
                        return Ok(conversion::convert_value(&context.functions, value, input.result_type(), target)?);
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
                let assignment = values::decimal::assign_decimal(source.as_deref(), target, context);
                match assignment.value.map_err(Error::Decimal)? {
                    Some(value) => Ok(ScalarValue::decimal_with_type(target, value)?),
                    None => Ok(ScalarValue::NULL),
                }
            }
            PhysicalExprKind::Case { selector, arms, otherwise, text_type } => {
                let subject = selector.as_ref().map(|selector| child(&selector.input)).transpose()?;
                let mut selected = otherwise.as_ref();
                for (index, (condition, value)) in arms.iter().enumerate() {
                    context.check_iteration(index)?;
                    let matches = match selector.as_ref().zip(subject.as_ref()) {
                        None => operand(condition)?.view()?.truth()? == Truth::True,
                        Some((selector, subject)) => {
                            let comparison = selector.comparisons.get(index).ok_or(Error::InvalidProgram)?;
                            comparison.test(subject, || child(condition), selector.input.result_type(),
                                condition.result_type(), context)? == Truth::True
                        }
                    };
                    if matches {
                        selected = Some(value);
                        break;
                    }
                }
                match selected {
                    Some(result) => text_result(child(result)?, result.result_type(), *text_type),
                    None => Ok(ScalarValue::NULL),
                }
            }
        }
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

/// Rows are evaluated on demand; the next value can fail after startup.
pub type SetRows = Box<dyn Iterator<Item = Result<Vec<ScalarValue>, Error>> + Send>;

/// A set-valued expression can borrow statement services again on each
/// pull. Exhaustion is permanent, including when a sibling keeps producing.
pub struct SetCursor(Option<CursorRows>);

enum CursorRows {
    Rows(SetRows),
    Json(Box<JsonRows>),
}

impl SetCursor {
    pub fn from_rows(rows: SetRows) -> Self {
        Self(Some(CursorRows::Rows(rows)))
    }

    pub fn needs_outer(&self) -> bool {
        // JSON_TABLE column paths can still refer to outer bindings.
        matches!(&self.0, Some(CursorRows::Json(rows)) if matches!(rows.as_ref(), JsonRows::Table(_)))
    }

    pub fn next_row(
        &mut self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<Option<Vec<ScalarValue>>, Error> {
        let mut row = Vec::new();
        Ok(self.append_next(&mut row, parameters, context)?.then_some(row))
    }

    /// Only a JSONB result slot can discard the path value without
    /// performing further type checks or conversions.
    pub fn count_path_batch(
        &mut self,
        limit: std::num::NonZeroUsize,
        context: EvalContext<'_>,
    ) -> Result<Option<usize>, Error> {
        let Some(CursorRows::Json(cursor)) = &mut self.0 else { return Ok(None) };
        let JsonRows::Query(rows) = cursor.as_mut() else { return Ok(None) };
        Ok(Some(rows.count_batch(limit, context.functions)?))
    }

    /// Visit a streaming table directly. Other cursors remain untouched so
    /// the caller can use the normal owned or zipped row interface.
    pub fn visit_table_batch(
        &mut self,
        limit: std::num::NonZeroUsize,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        mut visit: impl FnMut(&[ScalarValue]) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        let Some(CursorRows::Json(cursor)) = &mut self.0 else { return Ok(false) };
        let JsonRows::Table(rows) = cursor.as_mut() else { return Ok(false) };
        if rows.visit_rows(limit, parameters, context, &mut visit)? {
            self.0 = None;
        }
        Ok(true)
    }

    /// Append exactly one member row. An exhausted set appends nothing,
    /// which is distinct from a row containing a single NULL.
    pub fn append_next(
        &mut self,
        output: &mut Vec<ScalarValue>,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<bool, Error> {
        let row = match &mut self.0 {
            Some(CursorRows::Rows(rows)) => rows.next().transpose()?,
            Some(CursorRows::Json(rows)) => match rows.as_mut() {
                JsonRows::Table(rows) => {
                    let exhausted = rows.visit_rows(std::num::NonZeroUsize::MIN, parameters, context, &mut |row| {
                        output.extend_from_slice(row);
                        Ok(())
                    })?;
                    if !exhausted {
                        return Ok(true);
                    }
                    None
                }
                JsonRows::Query(rows) => {
                    if let Some(value) = rows.next_value(context.functions)? {
                        if output.capacity() == 0 {
                            *output = vec![value];
                        } else {
                            output.push(value);
                        }
                        return Ok(true);
                    }
                    None
                }
            },
            None => return Ok(false),
        };
        let Some(row) = row else {
            self.0 = None;
            return Ok(false);
        };
        if output.capacity() == 0 {
            *output = row;
        } else {
            output.extend(row);
        }
        Ok(true)
    }
}
