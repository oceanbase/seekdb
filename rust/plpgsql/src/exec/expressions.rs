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

//! Each invocation owns its bindings. Repeated expressions in one scope
//! can share a binding, but each evaluation reads the current frame.
//! SQL decides which plans can be evaluated again with new inputs.

use super::{Datum, Destination, Evaluated, Execution, Expression, Oid, ScalarValue, Scope};
use sql_spi::{ExpressionUse, Plan};

pub(super) struct Bound<'a> {
    plan: Box<dyn Plan + 'a>,
    result_type: Oid,
    parameterized: bool,
}

impl Bound<'_> {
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
    /// Only a missing or invalidated binding may be prepared again.
    /// An evaluation error must propagate without retrying the expression.
    pub(super) fn try_bound(&mut self, expr: &Expression) -> error::Result<Option<Evaluated>> {
        let Some(index) = expr.binding else { return Ok(None) };
        let Some(Some(bound)) = self.frame.expressions.get(index) else { return Ok(None) };
        match bound.plan.try_evaluate_with(&|i| self.frame.scalar_at(i)) {
            Ok(Some(value)) => Ok(Some(bound.result(value))),
            Err(error) => Err(self.expression_error(expr, error)),
            Ok(None) => {
                self.frame.expressions[index] = None;
                Ok(None)
            }
        }
    }

    pub(super) fn prepare_expression(
        &mut self,
        expr: &Expression,
        scope: Scope,
        operand: Option<&super::CaseOperand<'_>>,
    ) -> error::Result<Evaluated> {
        let destination = match &expr.row {
            Some(flags) => Destination::Row(flags),
            None => Destination::Expression(expr.assignment.as_deref()),
        };
        let result = if let Some(index) = expr.binding {
            let usage = self.frame.program.expression_uses[index];
            let start = super::Bindings::Locals(&self.frame, scope).bind(self.host, |bind| {
                self.host.start_expression(&expr.sql, bind, usage)
            })?;
            let plan = match start {
                sql_spi::Expression::Plan(plan) => plan,
                sql_spi::Expression::Scalar {
                    ty,
                    parameterized,
                    constant,
                    result,
                } => {
                    let value = result
                        .map_err(|err| self.read_error(&expr.sql, destination, constant, err))?;
                    return Ok(Evaluated {
                        ty,
                        parameterized,
                        value: Datum::from_scalar(ty, value),
                    });
                }
            };
            // Field positions can change after a record assignment. Only
            // direct scalar datum numbers are stable across evaluations.
            let reusable = plan.expression_parameters().is_some_and(|slots| {
                slots
                    .iter()
                    .all(|&slot| self.frame.scalar_at(slot).is_some())
            });
            let result_type = match plan.columns() {
                [(_, ty)] => ty.builtin(),
                _ => None,
            };
            if let (true, Some(result_type)) = (reusable, result_type) {
                // The first result has the same scalar contract as later
                // evaluations. Avoid constructing a temporary record for it.
                let value = plan
                    .read_scalar()
                    .map_err(|err| self.read_error(&expr.sql, destination, plan.constant(), err))?;
                let bound = Bound {
                    result_type,
                    parameterized: plan.parameterized(),
                    plan,
                };
                let result = bound.result(value);
                if matches!(usage, ExpressionUse::Repeated) {
                    if self.frame.expressions.is_empty() {
                        self.frame
                            .expressions
                            .resize_with(self.frame.program.expression_uses.len(), || None);
                    }
                    self.frame.expressions[index] = Some(bound);
                }
                return Ok(result);
            }
            self.read_plan(&expr.sql, destination, &*plan)?
        } else {
            self.block_query(
                &expr.sql,
                destination,
                match operand {
                    Some(value) => super::Bindings::Case(&self.frame, scope, value),
                    None => super::Bindings::Locals(&self.frame, scope),
                },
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
            value: field.value.expression(self.host.types(), field.ty)?,
            parameterized,
        })
    }
}
