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
}

impl Bound<'_> {
    #[inline]
    fn evaluate(&self, frame: &[Datum]) -> error::Result<Option<Evaluated>> {
        let Some(slots) = self.plan.expression_parameters() else { return Ok(None) };
        let value = self.plan.try_evaluate_with(&|index| {
            static NULL: ScalarValue = ScalarValue::NULL;
            match frame.get(*slots.get(index)?)? {
                Datum::Null => Some(&NULL),
                Datum::Scalar(_, value) => Some(value),
                _ => None,
            }
        })?;
        Ok(value.map(|value| self.result(value)))
    }

    #[inline]
    fn result(&self, value: ScalarValue) -> Evaluated {
        Evaluated {
            ty: self.result_type,
            value: Datum::from_scalar(self.result_type, value),
            parameterized: self.parameterized,
        }
    }
}

impl Execution<'_> {
    #[inline]
    pub(super) fn query_expression(
        &mut self,
        expr: &Expression,
        scope: Scope,
    ) -> error::Result<Evaluated> {
        if let Some(Some(bound)) = self.frame.expressions.get(expr.site) {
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
            let plan = super::Bindings::Locals(&self.frame, scope).bind(self.host, |bind| {
                self.host.prepare(&expr.sql, bind, sql_spi::Purpose::Expression)
            })?;
            // Field positions can change after a record assignment. Only
            // direct scalar datum numbers are stable across evaluations.
            let reusable = plan.expression_parameters().is_some_and(|slots| {
                slots.iter().all(|&slot| {
                    matches!(self.frame.slots.get(slot), Some(Datum::Null | Datum::Scalar(..)))
                })
            });
            let result_type = match plan.columns() {
                [(_, ty)] => ty.builtin(),
                _ => None,
            };
            if let (true, Some(result_type)) = (reusable, result_type) {
                // The first result has the same scalar contract as later
                // evaluations. Avoid constructing a temporary record for it.
                let rows = self.read_rows(&expr.sql, destination, &*plan)?;
                let value = rows.first.into_iter().flatten().next().unwrap_or(ScalarValue::NULL);
                let bound = Bound {
                    result_type,
                    parameterized: plan.parameterized(),
                    plan,
                };
                let result = bound.result(value);
                if self.frame.expressions.is_empty() {
                    self.frame.expressions.resize_with(self.frame.program.expression_count, || None);
                }
                self.frame.expressions[expr.site] = Some(bound);
                return Ok(result);
            }
            self.read_plan(&expr.sql, destination, &*plan)?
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
