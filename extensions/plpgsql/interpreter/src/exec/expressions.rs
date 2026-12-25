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

//! Each invocation binds executed expression sites independently.
//! SQL decides which plans can be evaluated again with new inputs.

use super::{Datum, Destination, Evaluated, Execution, Expression, Oid, ScalarValue, Scope};
use sql_spi::Plan;

pub(super) struct Bound<'a> {
    plan: Box<dyn Plan + 'a>,
    result_type: Oid,
    parameterized: bool,
    slots: Vec<usize>,
    arguments: Option<Vec<ScalarValue>>,
}

impl Bound<'_> {
    fn evaluate(&mut self, frame: &[Datum]) -> error::Result<Option<Evaluated>> {
        let value = if let Some(arguments) = &mut self.arguments {
            let result = (|| {
                for &slot in &self.slots {
                    arguments.push(frame[slot].scalar()?);
                }
                self.plan.try_evaluate(arguments)
            })();
            arguments.clear();
            result?
        } else {
            let Some(lazy) = self.plan.lazy_evaluator() else { return Ok(None) };
            lazy.try_evaluate_with(&|index| {
                static NULL: ScalarValue = ScalarValue::NULL;
                match &frame[*self.slots.get(index)?] {
                    Datum::Null => Some(&NULL),
                    Datum::Scalar(_, value) => Some(value),
                    _ => None,
                }
            })?
        };
        let Some(value) = value else { return Ok(None) };
        Ok(Some(Evaluated {
            ty: self.result_type,
            value: Datum::from_scalar(self.result_type, value),
            parameterized: self.parameterized,
        }))
    }
}

impl Execution<'_> {
    pub(super) fn query_expression(
        &mut self,
        expr: &Expression,
        scope: Scope,
    ) -> error::Result<Evaluated> {
        if let Some(Some(bound)) = self.frame.expressions.get_mut(expr.site) {
            if let Some(result) = bound.evaluate(&self.frame.slots)? {
                return Ok(result);
            }
            // Invalidation is reported before SQL executes. An execution
            // error above is propagated, never retried.
            self.frame.expressions[expr.site] = None;
        }
        self.prepare_expression(expr, scope)
    }

    fn prepare_expression(
        &mut self,
        expr: &Expression,
        scope: Scope,
    ) -> error::Result<Evaluated> {
        let destination = match &expr.row {
            Some(flags) => Destination::Row(flags),
            None => Destination::Expression(expr.assignment.as_deref()),
        };
        let result = if expr.row.is_none() {
            let (plan, slots) =
                crate::params::prepare_expression(self.host, &self.frame, scope, &expr.sql)?;
            let result = self.read_plan(&expr.sql, destination, &*plan)?;
            let result_type = match plan.columns() {
                [(_, ty)] => ty.builtin(),
                _ => None,
            };
            if let (Some(slots), Some(result_type)) = (slots, result_type) {
                if self.frame.expressions.is_empty() {
                    self.frame.expressions.resize_with(self.frame.program.expression_count, || None);
                }
                self.frame.expressions[expr.site] = Some(Box::new(Bound {
                    result_type,
                    parameterized: plan.parameterized(),
                    arguments: plan.lazy_evaluator().is_none().then(|| Vec::with_capacity(slots.len())),
                    plan,
                    slots,
                }));
            }
            result
        } else {
            self.block_query(
                &expr.sql,
                destination,
                super::Bindings::Locals(&self.frame, scope),
            )?
        };
        let parameterized = result.parameterized;
        if expr.row.is_some() {
            return Ok(Evaluated {
                ty: Oid::RECORD,
                value: result.row,
                parameterized,
            });
        }
        let Datum::Row(_, fields) = result.row else {
            return Err(sql_error::invalid_row());
        };
        let [field] = <[_; 1]>::try_from(fields).map_err(|_| sql_error::unsupported())?;
        Ok(Evaluated {
            ty: field.ty.oid(),
            value: field.value,
            parameterized,
        })
    }
}
