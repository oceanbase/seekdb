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

mod query;
use super::super::compile::{IntLoop, Loop, LoopKind, Query};
use super::{
    Datum, Diagnostic, Execution, Expression, Flow, Jump, Oid, ScalarValue, Scope, SqlState,
    Statement,
};
use std::ops::ControlFlow;

impl LoopKind {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Loop => "LOOP",
            Self::Foreach(_) => "FOREACH over array",
            Self::While(_) => "WHILE",
            Self::Integer(_) => "FOR with integer loop variable",
            Self::Query(_, Query::Static(_)) => "FOR over SELECT rows",
            Self::Query(_, Query::Dynamic { .. }) => "FOR over EXECUTE statement",
            Self::Cursor(..) => "FOR over cursor",
        }
    }
}

impl Execution<'_> {
    pub(super) fn run_loop(&mut self, spec: &Loop, stmt: &Statement) -> error::Result<Flow> {
        let control = self.host;
        match &spec.kind {
            LoopKind::Cursor(target, open) => self.with_cursor(open, stmt, Some((spec, target))),
            LoopKind::Query(target, query) => {
                #[cfg(debug_assertions)]
                const LOOP_RED_ZONE: usize = 4 * 1024 * 1024;
                #[cfg(not(debug_assertions))]
                const LOOP_RED_ZONE: usize = 1024 * 1024;
                #[cfg(debug_assertions)]
                const LOOP_STACK_SIZE: usize = 12 * 1024 * 1024;
                #[cfg(not(debug_assertions))]
                const LOOP_STACK_SIZE: usize = 4 * 1024 * 1024;
                stacker::maybe_grow(LOOP_RED_ZONE, LOOP_STACK_SIZE, || {
                    self.for_query(spec, stmt, target, query)
                })
            }
            LoopKind::Foreach(array) => Ok(self
                .foreach(array, stmt, |this| this.iteration(spec))?
                .unwrap_or(Flow::Next)),
            LoopKind::Integer(range) => {
                let (mut i, end, step) = self
                    .bounds(range, stmt.scope)
                    .map_err(|err| self.context(err, stmt, spec.kind.label()))?;
                let mut flow = Flow::Next;
                let mut found = false;
                while if range.reverse { i >= end } else { i <= end } {
                    control.check()?;
                    found = true;
                    self.frame.slots[range.slot] =
                        Datum::Scalar(Oid::INT4, ScalarValue::bigint(i.into()));
                    if let ControlFlow::Break(result) = self.iteration(spec)? {
                        flow = result;
                        break;
                    }
                    let Some(next) = i.checked_add(step) else {
                        break;
                    };
                    i = next;
                }
                self.frame.set_found(found);
                Ok(flow)
            }
            LoopKind::Loop | LoopKind::While(_) => loop {
                control.check()?;
                if let LoopKind::While(expr) = &spec.kind {
                    if !self.condition(expr, stmt)? {
                        return Ok(Flow::Next);
                    }
                }
                if let ControlFlow::Break(result) = self.iteration(spec)? {
                    return Ok(result);
                }
            },
        }
    }

    pub(super) fn iteration(&mut self, spec: &Loop) -> error::Result<ControlFlow<Flow>> {
        Ok(match self.statements(&spec.body)? {
            Flow::Next => ControlFlow::Continue(()),
            Flow::Jump(Jump::Continue(target)) if target == spec.offset => {
                ControlFlow::Continue(())
            }
            Flow::Jump(Jump::Exit(target)) if target == spec.offset => {
                ControlFlow::Break(Flow::Next)
            }
            flow => ControlFlow::Break(flow),
        })
    }

    fn bounds(&mut self, spec: &IntLoop, scope: Scope) -> error::Result<(i32, i32, i32)> {
        let mut integer = |expr: &Expression, message: &'static str| -> error::Result<i32> {
            let datum = self
                .evaluate(expr, scope)?
                .cast(self.host.types(), Oid::INT4)?;
            let value = datum
                .scalar()?
                .as_i64()
                .map_err(|_| sql_error::invalid_row())?
                .ok_or_else(|| Diagnostic::error(SqlState::NULL_VALUE_NOT_ALLOWED, message))?;
            Ok(value as i32)
        };
        let lower = integer(&spec.lower, "lower bound of FOR loop cannot be null")?;
        let upper = integer(&spec.upper, "upper bound of FOR loop cannot be null")?;
        let step = if let Some(step) = &spec.step {
            integer(step, "BY value of FOR loop cannot be null")?
        } else {
            1
        };
        if step <= 0 {
            return Err(Diagnostic::error(
                SqlState::INVALID_PARAMETER_VALUE,
                "BY value of FOR loop must be greater than zero",
            )
            .into());
        }
        Ok((lower, upper, if spec.reverse { -step } else { step }))
    }
}
