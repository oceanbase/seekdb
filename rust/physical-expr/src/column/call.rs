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

//! Argument expressions share the caller's selection and memo. Evaluate
//! every argument before applying the resolved strictness policy.

use super::*;
use crate::{diagnostic, record, FunctionAssertion, FunctionNotice, SetRows};
use sql_function::ScalarFunction;
use sql_types::Oid;
use std::cell::RefCell;

// Release the RefCell borrow before evaluating children. Always return
// just the empty allocation, including on cancellation or a partial write.
pub(super) struct Arguments<'a> {
    slot: Option<&'a RefCell<Vec<Vector>>>,
    columns: Vec<Vector>,
}

impl Drop for Arguments<'_> {
    fn drop(&mut self) {
        if let Some(slot) = self.slot {
            self.columns.clear();
            slot.replace(std::mem::take(&mut self.columns));
        }
    }
}

impl Arguments<'_> {
    // All operand expressions have already run. A skipped STRICT call
    // doesn't need to decode the other arguments into a retained row.
    fn has_null(&self, position: usize) -> Result<bool, Error> {
        for column in &self.columns {
            if column.is_null(position)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn read(
        &self,
        evaluation: &ColumnEvaluation<'_>,
        arguments: &[Arc<PhysicalExpr>],
        position: usize,
    ) -> Result<Vec<ScalarValue>, Error> {
        let rows = RowSet::Range(position..position + 1);
        let len = evaluation.length();
        let views = self
            .columns
            .iter()
            .zip(arguments)
            .map(|(column, argument)| {
                column_batch::VectorRef::new(column, argument.result_type(), &rows, len)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let input = sql_function::FunctionInput::new(&views, &rows, len, &evaluation.cache)?;
        Ok(input.read(0, evaluation.context.functions.control)?)
    }
}

impl<'a> ColumnEvaluation<'a> {
    pub(super) fn arguments(
        &self,
        arguments: &'a [Arc<PhysicalExpr>],
        rows: &RowSet,
    ) -> Result<Arguments<'_>, Error> {
        let slot = match (self.workspace, arguments.first().map(|arg| arg.target())) {
            (Some(workspace), Some(ResultTarget::FunctionArgument { site, .. })) => {
                Some(workspace.arguments.get(site).ok_or(Error::InvalidProgram)?)
            }
            _ => None,
        };
        let mut frame = Arguments {
            slot,
            columns: slot.map(RefCell::take).unwrap_or_default(),
        };
        frame
            .columns
            .try_reserve(arguments.len())
            .map_err(|_| column_batch::BatchError::MemoryLimit)?;
        for (index, argument) in arguments.iter().enumerate() {
            self.context.check_iteration(index)?;
            frame.columns.push(self.operand(argument, rows)?);
        }
        Ok(frame)
    }

    pub(super) fn call(
        &self,
        result: &SqlType,
        rows: &RowSet,
        arguments: &'a [Arc<PhysicalExpr>],
        function: &dyn ScalarFunction,
    ) -> Result<Vector, Error> {
        let frame = self.arguments(arguments, rows)?;
        let arguments = frame
            .columns
            .iter()
            .zip(arguments.iter().map(|argument| argument.result_type()));
        self.invoke(result, rows, arguments, function)
    }

    pub(super) fn invoke<'v>(
        &self,
        result: &SqlType,
        rows: &RowSet,
        arguments: impl IntoIterator<Item = (&'v Vector, &'v SqlType)> + Clone,
        function: &dyn ScalarFunction,
    ) -> Result<Vector, Error> {
        let context = sql_function::FunctionContext {
            batch_row: (!matches!(self.input, Source::Chunk(_)))
                .then(|| (self.source_position(0), &self.cache)),
            ..self.context.functions
        };
        Ok(sql_function::execute(
            function,
            &context,
            arguments,
            result,
            rows,
            self.length(),
            &self.cache,
        )?)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sql_call(
        &self,
        result: &SqlType,
        rows: &RowSet,
        arguments: &'a [Arc<PhysicalExpr>],
        body: &PhysicalExpr,
        strict: bool,
        assertions: &[FunctionAssertion],
        notices: &[FunctionNotice],
        function: Oid,
        plpgsql: bool,
    ) -> Result<Vector, Error> {
        let frame = self.arguments(arguments, rows)?;
        self.collect(result, rows, |position| {
            if strict && frame.has_null(position)? {
                return Ok(ScalarValue::NULL);
            }
            let inputs = &frame.read(self, arguments, position)?;
            let context = self.at(position);
            let body_input = ColumnEvaluation::values(inputs, &[], context);
            for check in assertions {
                check.check(&body_input)?;
            }
            if let Some(emit) = context.notice {
                for notice in notices {
                    emit(notice.render(inputs, Some(context.functions))?);
                }
            }
            body_input.value(body).map_err(|error| {
                if !plpgsql || matches!(error, Error::Interrupted(_)) {
                    return error;
                }
                let Some(site) = context.functions.services.pl_return_context(function) else {
                    return error;
                };
                let mut report = diagnostic::diagnostic(error);
                report.context = Some(match report.context {
                    Some(inner) => format!("{inner}\n{site}"),
                    None => site,
                });
                Error::Function(Box::new(report))
            })
        })
    }

    /// A set expands one input position, and its iterator can outlive this
    /// guard. The service owns all retained values and their memory charge.
    pub fn set(
        &self,
        expr: &'a PhysicalExpr,
        memory: &dyn column_batch::MemoryAccount,
    ) -> Result<SetRows, Error> {
        let position = self.only_position()?;
        let context = self.at(position);
        let fields: &[(String, sql_types::Oid)] = match expr.kind() {
            PhysicalExprKind::SessionCall { fields, .. } => fields,
            _ => &[],
        };
        let result = expr.result_type();
        if result.base_type().is_composite()
            && !expr.returns_set()
            && fields.is_empty()
            && !matches!(
                expr.kind(),
                PhysicalExprKind::SqlCall {
                    returns_set: true,
                    ..
                }
            )
        {
            let types = context
                .functions
                .services
                .composite_types(result.base_type().oid())?;
            let value = self.value(expr)?;
            let row = record::expand(&value, types)?;
            return Ok(Box::new(std::iter::once(Ok(row))));
        }
        let set = match expr.kind() {
            PhysicalExprKind::Call {
                function,
                arguments,
                ..
            } => function
                .row_function()
                .map(|function| (function, arguments.as_ref())),
            PhysicalExprKind::SessionCall {
                function,
                arguments,
                ..
            } if function.returns_set()
                || !fields.is_empty()
                || !function.output_fields().is_empty()
                || matches!(function, SessionFunction::JsonPopulate { scan: true, .. }) =>
            {
                Some((*function, arguments.as_slice()))
            }
            _ => None,
        };
        let Some((function, arguments)) = set else {
            let value = self.value(expr)?;
            let row = if let Some(fields) = result.record_fields() {
                let types = fields.iter().map(|(_, ty)| ty.clone()).collect();
                record::expand(&value, types)?
            } else {
                vec![value]
            };
            return Ok(Box::new(std::iter::once(Ok(row))));
        };
        let frame = self.arguments(arguments, self.rows())?;
        if function.strict() && frame.has_null(position)? {
            if function.returns_set() {
                return Ok(Box::new(std::iter::empty()));
            }
            let width = fields.len().max(function.output_fields().len());
            let row = vec![ScalarValue::NULL; width];
            return Ok(Box::new(std::iter::once(Ok(row))));
        }
        let args = frame.read(self, arguments, position)?;
        drop(frame);
        let rows = context.functions.services.call_set(
            function,
            &args,
            expr.result_type(),
            fields,
            &|index| arguments[index].result_type().base_type().oid(),
            memory,
        )?;
        Ok(Box::new(rows.map(|row| row.map_err(Error::from))))
    }
}
