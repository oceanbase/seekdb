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
    query::Prepared, sql_context, Action, Bindings, Cursor, Datum, Destination, Diagnostic,
    ExecContext, Execution, Expression, Flow, IntoTarget, Oid, ScalarValue, Scope, SqlState,
    Statement,
};
use crate::rows::DeferredChecks;
use crate::session::functions::{Calls, CursorPull};
use parser::CursorDirection;
use std::{cell::RefCell, num::NonZeroUsize, ops::ControlFlow};

#[derive(Clone, Copy)]
pub(in crate::session::ddl::block) struct Run<'a> {
    pub control: ExecContext<'a>,
    pub pull: Option<&'a CursorPull<'a>>,
}

impl Run<'_> {
    fn next(
        self,
        id: u64,
        pending: Option<&mut DeferredChecks>,
    ) -> error::Result<Option<Vec<ScalarValue>>> {
        self.pull.ok_or_else(sql_error::unsupported)?(id, pending)
    }
}

pub(super) fn until_close(body: &[Statement], slot: usize) -> (&[Statement], &[Statement]) {
    let end = body.iter().position(|stmt| {
        matches!(&stmt.action, Action::Cursor(op) if matches!(**op, Cursor::Close(s) if s == slot))
    });
    body.split_at(end.map_or(body.len(), |i| i + 1))
}

impl Execution<'_, '_> {
    fn cursor_can_escape(&self, generated: bool, flow: &Flow, last: &Statement) -> bool {
        if !self.session.pl_portals.implicit || self.session.pl_stack.borrow().len() != 1 {
            return true;
        }
        if !generated && self.frame.routine_oid != Oid::INVALID {
            return true;
        }
        match flow {
            Flow::Return(Datum::Null) => false,
            Flow::Return(Datum::Scalar(ty, _)) => ty.sql_type().is_text(),
            Flow::Next => !self
                .frame
                .program
                .root
                .body
                .last()
                .is_some_and(|end| std::ptr::eq(end, last)),
            _ => true,
        }
    }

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
        tail: &[Statement],
    ) -> error::Result<Flow> {
        let label = stmt.action.label();
        let mut outcome = None;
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
                            let access = self.access()?;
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
                let access = self.access()?;
                let mut locator = None;
                let Prepared {
                    plan,
                    parameters,
                    source,
                    start,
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
                let checks = RefCell::default();
                let mut functions = Calls::new(self.session, &access).with_cursors(run.pull);
                if self.pending.is_some() {
                    functions = functions.with_checks(&checks);
                }
                let result = functions.evaluate(|eval| {
                    plan.execute(&parameters, &access, control, eval, |batches| {
                        let batches = RefCell::new(batches);
                        let pull = |requested, pending: Option<&mut DeferredChecks>| {
                            if requested != id {
                                return run.next(requested, pending);
                            }
                            let batch = batches.borrow_mut().next_batch(NonZeroUsize::MIN)?;
                            if let Some(pending) = pending {
                                pending.append(checks.take());
                            }
                            Ok(batch.and_then(|mut rows| rows.pop()))
                        };
                        let nested = Run {
                            control,
                            pull: Some(&pull),
                        };
                        outcome = Some(match loop_body {
                            Some((spec, target)) => {
                                self.cursor_loop(&name, id, spec, target, stmt, nested)
                            }
                            None => self.statements(tail, nested),
                        });
                        if let Some(Ok(flow)) = &outcome {
                            if loop_body.is_none() && portals.needs_detach(&name, id) {
                                if self.cursor_can_escape(
                                    generated,
                                    flow,
                                    tail.last().unwrap_or(stmt),
                                ) {
                                    portals.with_rows(&name, id, |rows| {
                                        rows.fill(portals, control, None, || {
                                            nested.next(id, self.pending.as_deref_mut())
                                        })
                                    })?;
                                } else {
                                    portals.close(&name, false)?;
                                }
                            }
                        }
                        Ok(())
                    })
                });
                if loop_body.is_some() {
                    portals.close(&name, true)?;
                    if generated && result.is_ok() && matches!(outcome, Some(Ok(_))) {
                        self.frame.slots[open.slot] = Datum::Null;
                    }
                }
                result.map_err(|error| sql_context(error, &source, start))
            })
            .map_err(|error| self.context(error, stmt, label))?;
        outcome.ok_or_else(sql_error::invalid_row)?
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
            let n = rows.advance(portals, run.control, motion, into.is_none(), || {
                run.next(id, self.pending.as_deref_mut())
            })?;
            if let Some(target) = into {
                let row = rows.row(self.access()?.resolver()?)?;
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
