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
    diagnostic_value, record,
    with_standalone_context, program::{Frame, InputValue, Operand, Program}, Error, EvalContext, FunctionAssertion,
    FunctionNotice, InputSlot, PhysicalExpr, PhysicalExprKind,
};
use sql_function::FunctionContext;
use sql_types::{postgres::{routines::SessionFunction, NoticeArgument}, Oid, SqlType};
use std::{borrow::Cow, sync::Arc};
use values::{RowAccess, ScalarValue, ScalarValueView, Truth};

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
            let row = record::expand(&value, types.to_vec())?;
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
            let row = if let Some(fields) = result.record_fields() {
                let types = fields.iter().map(|(_, ty)| ty.clone()).collect();
                record::expand(&value, types)?.into()
            } else {
                value.into()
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
            return Ok(Box::new(std::iter::once(Ok(row.into()))));
        }
        let set = sql_function::SetContext {
            fields,
            argument_type: &|index| arguments[index].result_type().base_type().oid(),
            reserve,
        };
        Ok(context.functions.services.call_set_in(function, &args, self.result_type(), set)?)
    }

    pub fn evaluate_without_row(&self, parameters: &[ScalarValue], context: EvalContext<'_>) -> Result<ScalarValue, Error> {
        self.execute(&|_, _| Err::<&ScalarValue, _>(Error::MissingInput), parameters, &context, Frame::Local(0))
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
        program.run(read, context, frame)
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
