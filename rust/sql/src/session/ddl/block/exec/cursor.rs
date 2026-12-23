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
    portal::Motion,
};
use super::{
    query::Prepared, Bindings, Cursor, Datum, Destination, Diagnostic, Execution, Run,
    Expression, Flow, IntoTarget, Oid, Scope, SqlState, Statement,
};
use parser::CursorDirection;
use std::ops::ControlFlow;

impl Execution<'_, '_> {
    fn cursor_variable(&self, slot: usize) -> &str {
        self.frame.program.namespace.parameter_name(slot).unwrap()
    }

    pub(super) fn current_of(
        &self, parsed: &mut crate::ParsedStatement<'_>, scope: Scope, dynamic: bool,
    ) -> error::Result<Option<String>> {
        let Some(name) = parsed.take_current_of() else { return Ok(None) };
        if !dynamic {
            let ns = &self.frame.program.namespace;
            if let Some(slot) = ns.lookup(scope, None, &name) {
                if ns.types[slot] == Oid::REFCURSOR {
                    return self.portal_name(slot).map(Some);
                }
            }
        }
        Ok(Some(name))
    }

    fn portal_name(&self, slot: usize) -> error::Result<String> {
        match &self.frame.slots[slot] {
            Datum::Null => Err(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                format!(
                    r#"cursor variable "{}" is null"#,
                    self.cursor_variable(slot)
                ),
            )
            .into()),
            Datum::Scalar(Oid::REFCURSOR, value) => {
                Ok(scalar::postgres_text(value, Oid::REFCURSOR)?)
            }
            _ => Err(sql_error::invalid_row()),
        }
    }

    pub(super) fn with_cursor(
        &mut self,
        open: &Open,
        stmt: &Statement,
        run: Run<'_>,
        loop_body: Option<(&Loop, &IntoTarget)>,
    ) -> error::Result<Flow> {
        let label = stmt.action.label();
        self.session
            .with_block_depth(|| {
                let portals = &self.session.pl_portals;
                let control = run.control;
                let generated = matches!(self.frame.slots[open.slot], Datum::Null);
                let name = if generated {
                    None
                } else {
                    let name = self.portal_name(open.slot)?;
                    portals.available(&name)?;
                    Some(name)
                };
                let (query, scope) = match &open.source {
                    Source::Bound(args) => {
                        let def = &self.frame.program.namespace.cursors[&open.slot];
                        if let Some(args) = args {
                            let env = self.environment();
                            let access = env.access()?;
                            let super::QueryResult {
                                row,
                                processed: count,
                                ..
                            } = self.session.block_query(
                                &access,
                                args,
                                Destination::Expression(None),
                                Bindings::Locals(&self.frame, stmt.scope),
                                self.pending.as_deref_mut(),
                                run,
                            )?;
                            self.frame.processed(count);
                            self.assign_row(&def.parameters, row, count != 0)?;
                        }
                        (&def.query, def.scope)
                    }
                    Source::Query(query) => (query, stmt.scope),
                };
                let env = self.environment();
                let access = env.access()?;
                let mut locator = None;
                let Prepared {
                    plan, parameters, ..
                } = self.prepare_cursor_query(&access, query, scope, run, Some(&mut locator))?;
                let scroll = open.scroll.unwrap_or_else(|| plan.supports_backward_scan());
                let name = name.unwrap_or_else(|| portals.generate());
                if generated {
                    if self.frame.program.namespace.constants.contains(&open.slot) {
                        return Err(Diagnostic::error(
                            SqlState::ERROR_IN_ASSIGNMENT,
                            format!(
                                r#"variable "{}" is declared CONSTANT"#,
                                self.cursor_variable(open.slot)
                            ),
                        )
                        .into());
                    }
                    self.frame.assign(open.slot, diagnostics::text(&name))?;
                }
                let id =
                    portals.open(&name, plan.columns(), locator, scroll, loop_body.is_some(), control)?;
                portals.with_rows(&name, id, |rows| {
                    rows.start(portals, plan, parameters, access, control)
                })?;
                Ok((name, id, generated))
            })
            .map_err(|error| self.context(error, stmt, label))
            .and_then(|(name, id, generated)| {
                let Some((spec, target)) = loop_body else {
                    return Ok(Flow::Next);
                };
                let result = self.cursor_loop(&name, id, spec, target, stmt, run);
                self.session.pl_portals.close(&name, true)?;
                if generated && result.is_ok() {
                    self.frame.slots[open.slot] = Datum::Null;
                }
                result
            })
    }

    fn cursor_loop(
        &mut self,
        name: &str,
        id: u64,
        spec: &Loop,
        target: &IntoTarget,
        stmt: &Statement,
        run: Run<'_>,
    ) -> error::Result<Flow> {
        let mut found = false;
        let mut flow = Flow::Next;
        loop {
            run.control.check()?;
            let n = self
                .advance(name, id, Motion::Traverse(1), Some(target), run)
                .map_err(|e| self.context(e, stmt, spec.kind.label()))?;
            if n == 0 {
                break;
            }
            found = true;
            if let ControlFlow::Break(result) = self.iteration(spec, run)? {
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
        run: Run<'_>,
    ) -> error::Result<u64> {
        let portals = &self.session.pl_portals;
        portals.with_rows(name, id, |rows| {
            let n = rows.resume(
                self.session,
                Some(self.ddl.storage().transaction()),
                self.pending.as_deref_mut(),
                run,
                motion,
                into.is_none(),
            )?;
            if let Some(target) = into {
                let row = rows.row(self.environment().access()?.resolver()?)?;
                self.assign_row(target, row, n != 0)?;
            }
            Ok(n)
        })
    }

    pub(super) fn cursor_command(
        &mut self,
        command: &Cursor,
        stmt: &Statement,
        run: Run<'_>,
    ) -> error::Result<()> {
        let portals = &self.session.pl_portals;
        match command {
            Cursor::Close(slot) => portals.close(&self.portal_name(*slot)?, false),
            Cursor::Fetch {
                slot,
                direction,
                into,
            } => {
                let name = self.portal_name(*slot)?;
                let id = portals.id(&name)?;
                let motion = self.motion(direction, stmt.scope, run)?;
                let n = self.advance(&name, id, motion, into.as_ref(), run)?;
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
        run: Run<'_>,
    ) -> error::Result<Motion> {
        let mut count = |expr: &Expression| -> error::Result<i64> {
            self.evaluate(expr, scope, run)?
                .cast(Oid::INT4)?
                .scalar()?
                .as_i64()
                .map_err(scalar::Error::from)?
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
