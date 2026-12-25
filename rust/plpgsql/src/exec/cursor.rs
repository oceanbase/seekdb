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

use super::super::{
    compile::{Loop, Open, Source},
    diagnostics,
};
use super::{
    query::Prepared, Bindings, Cursor, Datum, Destination, Diagnostic, Execution, Expression, Flow,
    IntoTarget, Oid, Scope, SqlState, Statement,
};
use crate::syntax::CursorDirection;
use sql_types::query::CursorMotion as Motion;
use std::ops::ControlFlow;

impl super::Frame<'_> {
    fn cursor_variable(&self, slot: usize) -> &str {
        self.program.namespace.parameter_name(slot).unwrap()
    }

    pub(crate) fn portal_name(&self, slot: usize) -> error::Result<String> {
        match &self.slots[slot] {
            Datum::Null => Err(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                format!(
                    r#"cursor variable "{}" is null"#,
                    self.cursor_variable(slot)
                ),
            )
            .into()),
            Datum::Scalar(Oid::REFCURSOR, value) => {
                Ok(self.resolver.output(value, Oid::REFCURSOR)?)
            }
            _ => Err(sql_error::invalid_row()),
        }
    }
}

impl Execution<'_> {
    pub(super) fn with_cursor(
        &mut self,
        open: &Open,
        stmt: &Statement,
        loop_body: Option<(&Loop, &IntoTarget)>,
    ) -> error::Result<Flow> {
        let label = stmt.action.label();
        let mut opened = None;
        self.host
            .nested(&mut || {
                let portals = self.host;

                let generated = matches!(self.frame.slots[open.slot], Datum::Null);
                let name = if generated {
                    None
                } else {
                    let name = self.frame.portal_name(open.slot)?;
                    portals.available(&name)?;
                    Some(name)
                };
                let (query, scope) = match &open.source {
                    Source::Bound(args) => {
                        let def = &self.frame.program.namespace.cursors[&open.slot];
                        if let Some(args) = args {
                            let super::QueryResult {
                                row,
                                processed: count,
                                ..
                            } = self.block_query(
                                args,
                                Destination::Expression(None),
                                Bindings::Locals(&self.frame, stmt.scope),
                            )?;
                            self.frame.processed(count);
                            self.assign_row(&def.parameters, row, count != 0)?;
                        }
                        (&def.query, def.scope)
                    }
                    Source::Query(query) => (query, stmt.scope),
                };

                let Prepared { source, plan } = self.prepare_cursor_query(query, scope, true)?;
                let name = name.unwrap_or_else(|| portals.generate());
                if generated {
                    if self.frame.program.namespace.constants.contains(&open.slot) {
                        return Err(Diagnostic::error(
                            SqlState::ERROR_IN_ASSIGNMENT,
                            format!(
                                r#"variable "{}" is declared CONSTANT"#,
                                self.frame.cursor_variable(open.slot)
                            ),
                        )
                        .into());
                    }
                    self.frame.assign(open.slot, diagnostics::text(&name))?;
                }
                let id = plan.open(&name, &source, open.scroll, loop_body.is_some())?;
                opened = Some((name, id, generated));
                Ok(())
            })
            .map_err(|error| self.context(error, stmt, label))?;
        let (name, id, generated) = opened.ok_or_else(sql_error::invalid_row)?;
        let Some((spec, target)) = loop_body else {
            return Ok(Flow::Next);
        };
        let result = self.cursor_loop(&name, id, spec, target, stmt);
        self.host.close(&name, true)?;
        if generated && result.is_ok() {
            self.frame.slots[open.slot] = Datum::Null;
        }
        result
    }

    fn cursor_loop(
        &mut self,
        name: &str,
        id: u64,
        spec: &Loop,
        target: &IntoTarget,
        stmt: &Statement,
    ) -> error::Result<Flow> {
        let mut found = false;
        let mut flow = Flow::Next;
        loop {
            self.host.check()?;
            let n = self
                .advance(name, id, Motion::Traverse(1), Some(target))
                .map_err(|e| self.context(e, stmt, spec.kind.label()))?;
            if n == 0 {
                break;
            }
            found = true;
            if let ControlFlow::Break(result) = self.iteration(spec)? {
                flow = result;
                break;
            }
        }
        self.frame.set_found(found);
        Ok(flow)
    }

    fn advance(
        &mut self,
        name: &str,
        id: u64,
        motion: Motion,
        into: Option<&IntoTarget>,
    ) -> error::Result<u64> {
        let Some(target) = into else {
            return self.host.fetch(name, id, motion, false, None);
        };
        let retain_layout = matches!(target.slots.as_slice(), [crate::compile::Destination { slot, field: None }]
            if self.frame.program.namespace.types[*slot] == Oid::RECORD);
        self.host.fetch(
            name,
            id,
            motion,
            retain_layout,
            Some(&mut |columns, values, n| {
                let row = Datum::cursor_row(
                    self.host.types(),
                    columns,
                    values,
                    &self.host.layouts(name),
                )?;
                self.assign_row(target, row, n != 0)
            }),
        )
    }

    pub(super) fn cursor_command(
        &mut self,
        command: &Cursor,
        stmt: &Statement,
    ) -> error::Result<()> {
        let portals = self.host;
        match command {
            Cursor::Close(slot) => portals.close(&self.frame.portal_name(*slot)?, false),
            Cursor::Fetch {
                slot,
                direction,
                into,
            } => {
                let name = self.frame.portal_name(*slot)?;
                let id = portals.id(&name)?;
                let motion = self.motion(direction, stmt.scope)?;
                let n = self.advance(&name, id, motion, into.as_ref())?;
                self.frame.processed(n);
                Ok(())
            }
            Cursor::Open(_) => unreachable!(),
        }
    }

    fn motion(
        &mut self,
        direction: &CursorDirection<Expression>,
        scope: Scope,
    ) -> error::Result<Motion> {
        let mut count = |expr: &Expression| -> error::Result<i64> {
            self.evaluate(expr, scope)?
                .cast(self.host.types(), Oid::INT4)?
                .scalar()?
                .as_i64()
                .map_err(|_| sql_error::invalid_row())?
                .ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::NULL_VALUE_NOT_ALLOWED,
                        "relative or absolute cursor position is null",
                    )
                    .into()
                })
        };
        use CursorDirection::*;
        Ok(match direction {
            Next => Motion::Traverse(1),
            Prior => Motion::Traverse(-1),
            First => Motion::Absolute(1),
            Last => Motion::Absolute(-1),
            Absolute(expr) => Motion::Absolute(count(expr)?),
            Relative(expr) => Motion::Relative(count(expr)?),
            Count(expr) => Motion::Traverse(count(expr)?),
            Forward(expr) => {
                Motion::Traverse(expr.as_ref().map(count).transpose()?.unwrap_or(i64::MAX))
            }
            Backward(expr) => {
                Motion::Traverse(-expr.as_ref().map(count).transpose()?.unwrap_or(i64::MAX))
            }
        })
    }
}
