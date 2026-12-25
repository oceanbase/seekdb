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

//! Bind only executed expression sites, within a single loop and call.
//! SQL decides which plans can be evaluated again with new inputs.

use super::{Datum, Destination, Evaluated, Execution, Expression, Oid, ScalarValue, Scope};
use sql_spi::Plan;
use std::collections::BTreeMap;

pub(super) type Bindings<'a> = BTreeMap<(Scope, usize), Bound<'a>>;

pub(super) struct Bound<'a> {
    plan: Box<dyn Plan + 'a>,
    slots: Vec<usize>,
    arguments: Vec<ScalarValue>,
}

impl Bound<'_> {
    fn evaluate(
        &mut self,
        frame: &[Datum],
        resolver: super::Resolver<'_>,
    ) -> error::Result<Evaluated> {
        let [(_, ty)] = self.plan.columns() else {
            return Err(sql_error::invalid_row());
        };
        let result = (|| {
            for &slot in &self.slots {
                self.arguments.push(frame[slot].scalar()?);
            }
            self.plan.evaluate(&self.arguments)
        })();
        self.arguments.clear();
        Ok(Evaluated {
            ty: ty.oid(),
            value: Datum::read(resolver, ty.clone(), result?)?,
            parameterized: self.plan.parameterized(),
        })
    }
}

impl Execution<'_> {
    pub(super) fn query_expression(
        &mut self,
        expr: &Expression,
        scope: Scope,
    ) -> error::Result<Evaluated> {
        let destination = match &expr.row {
            Some(flags) => Destination::Row(flags),
            None => Destination::Expression(expr.assignment.as_deref()),
        };
        let result = if expr.row.is_none() && self.frame.expressions.is_some() {
            let key = (scope, expr.offset);
            if let Some(bound) = self
                .frame
                .expressions
                .as_mut()
                .and_then(|map| map.get_mut(&key))
            {
                return bound.evaluate(&self.frame.slots, self.frame.resolver);
            }
            let (plan, slots) =
                crate::params::prepare_expression(self.host, &self.frame, scope, &expr.sql)?;
            let result = self.read_plan(&expr.sql, destination, &*plan)?;
            if let Some(map) = &mut self.frame.expressions {
                if let Some(slots) = slots {
                    let bound = Bound {
                        plan,
                        slots,
                        arguments: Vec::new(),
                    };
                    map.insert(key, bound);
                } else {
                    map.clear();
                }
            }
            result
        } else {
            self.frame.expressions = None;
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
