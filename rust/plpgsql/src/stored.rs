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

//! Function bodies that index maintenance can run. A build, a write and a
//! later deletion must compute the same key from the same row, so a body may
//! only combine its arguments and variables. It cannot run SQL statements.
use super::compile::{Action, Block, Expression, LoopKind, Scope, Statement};
use super::exec::{self, Frame};
use super::params::CaseOperand;
use super::{Bindings, Call, Diagnostic, Host, Oid, ScalarValue, SqlState};
use sql_types::SqlType;

fn unsupported(form: impl std::fmt::Display) -> error::Error {
    Diagnostic::error(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("index maintenance does not support {form}"),
    )
    .into()
}

fn is_scalar(ty: Oid) -> bool {
    ty.as_builtin()
        .is_some_and(|ty| !ty.pseudo() && ty != Oid::REFCURSOR && ty.array_element().is_none())
}

struct Check<'a> {
    host: &'a dyn Host,
    // The declared types decide how expressions bind. Every value is NULL.
    frame: Frame<'a>,
    signature: &'a str,
}

pub(super) fn check(host: &dyn Host, call: &Call<'_>) -> error::Result<()> {
    let program = super::compile(call.types, &call.definition)?;
    let namespace = &program.namespace;
    if !is_scalar(call.definition.result.oid())
        || !namespace.cursors.is_empty()
        || !namespace.types.iter().all(|&ty| is_scalar(ty))
        || namespace.declared.values().any(SqlType::is_domain)
    {
        return Err(unsupported(
            "arguments, results or variables that are not built-in scalar types",
        ));
    }
    // Changing the column would change the keys without rebuilding the index.
    if namespace.column_types {
        return Err(unsupported("variables with the type of a table column"));
    }
    let frame = Frame::new(&program, host.types(), call.definition.args, call.arguments)?;
    Check {
        host,
        frame,
        signature: call.signature,
    }
    .block(&program.root)
}

impl Check<'_> {
    fn block(&self, block: &Block) -> error::Result<()> {
        for local in &block.locals {
            if let Some(default) = &local.default {
                let target = self.frame.program.namespace.types[local.slot];
                self.expression(default, local.scope, Some(target))
                    .map_err(|error| {
                        self.locate(
                            error,
                            local.line,
                            "during statement block local variable initialization",
                        )
                    })?;
            }
        }
        if !block.handlers.is_empty() {
            return Err(unsupported("EXCEPTION clauses"));
        }
        self.statements(&block.body)
    }

    fn statements(&self, body: &[Statement]) -> error::Result<()> {
        body.iter()
            .try_for_each(|statement| match &statement.action {
                // Nested statements report their own position.
                Action::Block(block) => self.block(block),
                Action::Loop(spec) => {
                    self.checked(statement, |this, scope| this.loop_header(&spec.kind, scope))?;
                    self.statements(&spec.body)
                }
                Action::If {
                    branches,
                    else_body,
                } => {
                    for (condition, body) in branches {
                        self.checked(statement, |this, scope| {
                            this.expression(condition, scope, Some(Oid::BOOL))
                        })?;
                        self.statements(body)?;
                    }
                    self.statements(else_body)
                }
                Action::Case {
                    operand,
                    branches,
                    else_body,
                } => {
                    let operand = operand
                        .as_ref()
                        .map(|(name, expr)| {
                            let ty = self.checked(statement, |this, scope| {
                                this.expression(expr, scope, None)
                            })?;
                            Ok::<_, error::Error>(CaseOperand {
                                name,
                                ty,
                                value: ScalarValue::NULL,
                            })
                        })
                        .transpose()?;
                    for (condition, body) in branches {
                        self.checked(statement, |this, scope| {
                            let bindings = match &operand {
                                Some(operand) => Bindings::Case(&this.frame, scope, operand),
                                None => Bindings::Locals(&this.frame, scope),
                            };
                            this.bound(condition, bindings, Some(Oid::BOOL))
                        })?;
                        self.statements(body)?;
                    }
                    self.statements(else_body.as_deref().unwrap_or_default())
                }
                action => self.checked(statement, |this, scope| this.action(action, scope)),
            })
    }

    fn action(&self, action: &Action, scope: Scope) -> error::Result<()> {
        match action {
            Action::Null
            | Action::Jump {
                condition: None, ..
            } => {}
            Action::Jump {
                condition: Some(condition),
                ..
            } => {
                self.expression(condition, scope, Some(Oid::BOOL))?;
            }
            Action::Assign {
                slot,
                path: None,
                value,
            } => {
                self.expression(
                    value,
                    scope,
                    Some(self.frame.program.namespace.types[*slot]),
                )?;
            }
            Action::Return(Some(value)) => {
                self.expression(value, scope, Some(self.frame.program.result.oid()))?;
            }
            Action::Perform(source) => {
                Bindings::Locals(&self.frame, scope)
                    .bind(self.host, |bind| self.host.check_stored(source, bind, None))
                    .map_err(|error| exec::sql_context(self.host, error, source))?;
            }
            Action::Raise(spec) => {
                for argument in spec.expressions() {
                    self.expression(argument, scope, None)?;
                }
            }
            Action::Assert { condition, message } => {
                self.expression(condition, scope, Some(Oid::BOOL))?;
                if let Some(message) = message {
                    self.expression(message, scope, None)?;
                }
            }
            Action::Assign { .. } => {
                return Err(unsupported("assignments to a field or an array element"));
            }
            Action::Sql { .. } => return Err(unsupported("SQL statements")),
            other => return Err(unsupported(format_args!("{} statements", other.label()))),
        }
        Ok(())
    }

    fn loop_header(&self, kind: &LoopKind, scope: Scope) -> error::Result<()> {
        match kind {
            LoopKind::Loop => {}
            LoopKind::While(condition) => {
                self.expression(condition, scope, Some(Oid::BOOL))?;
            }
            LoopKind::Integer(range) => {
                for bound in [&range.lower, &range.upper].into_iter().chain(&range.step) {
                    self.expression(bound, scope, Some(Oid::INT4))?;
                }
            }
            other => return Err(unsupported(format_args!("{} loops", other.label()))),
        }
        Ok(())
    }

    fn expression(
        &self,
        expr: &Expression,
        scope: Scope,
        target: Option<Oid>,
    ) -> error::Result<SqlType> {
        self.bound(expr, Bindings::Locals(&self.frame, scope), target)
    }

    fn bound(
        &self,
        expr: &Expression,
        bindings: Bindings<'_, '_>,
        target: Option<Oid>,
    ) -> error::Result<SqlType> {
        if expr.row.is_some() {
            return Err(unsupported("row values"));
        }
        bindings
            .bind(self.host, |bind| {
                self.host.check_stored(&expr.sql, bind, target)
            })
            .map_err(|error| exec::expression_context(self.host, expr, error))
    }

    fn checked<T>(
        &self,
        statement: &Statement,
        check: impl FnOnce(&Self, Scope) -> error::Result<T>,
    ) -> error::Result<T> {
        check(self, statement.scope).map_err(|error| {
            self.locate(
                error,
                statement.line,
                format_args!("at {}", statement.action.label()),
            )
        })
    }

    fn locate(
        &self,
        error: error::Error,
        line: usize,
        place: impl std::fmt::Display,
    ) -> error::Error {
        exec::annotate(self.host, error, |report| {
            exec::add_context(
                report,
                format!("PL/pgSQL function {} line {line} {place}", self.signature),
            );
        })
    }
}
