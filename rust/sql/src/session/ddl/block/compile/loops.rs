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

use super::{Action, Compiler, Expression, IntoTarget, Scope, Statement};
use catalog::Oid;
use parser::{BlockForSource, BlockLoop, BlockLoopKind, BlockName, Span};
use sql_error::{Diagnostic, SqlState};
use std::rc::Rc;

pub(in crate::session::ddl::block) struct IntLoop {
    pub slot: usize,
    pub reverse: bool,
    pub lower: Expression,
    pub upper: Expression,
    pub step: Option<Expression>,
}

pub(in crate::session::ddl::block) enum LoopKind {
    Loop,
    While(Expression),
    Integer(IntLoop),
    Foreach(Box<super::Foreach>),
    Query(IntoTarget, Query),
    Cursor(IntoTarget, Box<super::Open>),
}

pub(in crate::session::ddl::block) enum Query {
    Static(Vec<u8>),
    Dynamic {
        query: Expression,
        using: Vec<Expression>,
    },
}

pub(in crate::session::ddl::block) struct Loop {
    pub offset: usize,
    pub kind: LoopKind,
    pub body: Vec<Statement>,
}

#[derive(Clone, Copy)]
pub(in crate::session::ddl::block) enum Jump {
    Exit(usize),
    Continue(usize),
}

pub(super) struct Label {
    offset: usize,
    name: Option<Rc<str>>,
    is_loop: bool,
}

pub(super) enum Target {
    Query,
    Execute,
    Fetch,
}

impl Compiler<'_, '_, '_> {
    pub(super) fn enter_label(&mut self, offset: usize, name: &Option<Rc<str>>, is_loop: bool) {
        self.labels.push(Label {
            offset,
            name: name.clone(),
            is_loop,
        });
    }

    pub(super) fn leave_label(&mut self, end: Option<(usize, String)>) -> error::Result<()> {
        let start = self.labels.pop().unwrap();
        let Some((offset, end)) = end else {
            return Ok(());
        };
        let message = match start.name {
            None => format!(r#"end label "{end}" specified for unlabeled block"#),
            Some(name) if name.as_ref() == end => return Ok(()),
            Some(name) => format!(r#"end label "{end}" differs from block's label "{name}""#),
        };
        Err(Diagnostic::error(SqlState::SYNTAX_ERROR, message)
            .at_offset(offset)
            .into())
    }

    pub(super) fn jump(
        &self,
        is_exit: bool,
        label: Option<(usize, String)>,
        offset: usize,
    ) -> error::Result<Jump> {
        let target = if let Some((pos, name)) = label {
            let target = self.labels.iter().rev()
                .find(|item| item.name.as_deref() == Some(&name))
                .ok_or_else(|| Diagnostic::error(SqlState::SYNTAX_ERROR,
                    format!(r#"there is no label "{name}" attached to any block or loop enclosing this statement"#))
                    .at_offset(pos))?;
            if !is_exit && !target.is_loop {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    format!(r#"block label "{name}" cannot be used in CONTINUE"#),
                )
                .at_offset(pos)
                .into());
            }
            target
        } else {
            self.labels
                .iter()
                .rev()
                .find(|item| item.is_loop)
                .ok_or_else(|| {
                    let message = if is_exit {
                        "EXIT cannot be used outside a loop, unless it has a label"
                    } else {
                        "CONTINUE cannot be used outside a loop"
                    };
                    Diagnostic::error(SqlState::SYNTAX_ERROR, message).at_offset(offset)
                })?
        };
        Ok(if is_exit {
            Jump::Exit(target.offset)
        } else {
            Jump::Continue(target.offset)
        })
    }

    pub(super) fn query_target(
        &self,
        targets: &[(Span, BlockName)],
        scope: Scope,
        kind: Target,
    ) -> error::Result<IntoTarget> {
        let mut slots = Vec::with_capacity(targets.len());
        for (span, target) in targets {
            let name = &target.name;
            let slot = self.namespace.lookup(scope, target.label.as_deref(), name).ok_or_else(|| {
                if matches!(kind, Target::Fetch) || targets.len() > 1 || target.label.is_some() {
                    Diagnostic::error(SqlState::SYNTAX_ERROR, format!(r#""{name}" is not a known variable"#))
                } else {
                    let code = if matches!(kind, Target::Execute) { SqlState::DATATYPE_MISMATCH } else { SqlState::SYNTAX_ERROR };
                    Diagnostic::error(code, "loop variable of loop over rows must be a record variable or list of scalar variables")
                }.at_offset(span.start)
            })?;
            self.namespace.check_assignable(slot, span.start)?;
            let ty = self.namespace.types[slot];
            if targets.len() > 1 && (ty == Oid::RECORD || ty.as_builtin().is_none()) {
                if slots.is_empty() {
                    return Err(Diagnostic::error(
                        SqlState::SYNTAX_ERROR,
                        r#"syntax error at or near ",""#,
                    )
                    .at_offset(span.end)
                    .into());
                }
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    format!(r#""{name}" is not a scalar variable"#),
                )
                .at_offset(span.start)
                .into());
            }
            slots.push(slot);
        }
        Ok(IntoTarget {
            strict: false,
            slots,
        })
    }

    pub(super) fn compile_loop(
        &mut self,
        spec: BlockLoop,
        offset: usize,
        scope: Scope,
    ) -> error::Result<Action> {
        let label = spec.label.map(Rc::from);
        self.enter_label(offset, &label, true);
        let mut inner = scope;
        let kind = match spec.kind {
            BlockLoopKind::Loop => LoopKind::Loop,
            BlockLoopKind::Foreach {
                targets,
                slice,
                array,
            } => LoopKind::Foreach(Box::new(self.foreach(targets, slice, array, scope)?)),
            BlockLoopKind::While(expr) => LoopKind::While(self.expression(expr, scope)),
            BlockLoopKind::For { targets, source } => match source {
                BlockForSource::Cursor(cursor) => {
                    let [(_, name)] = targets.as_slice() else {
                        self.query_target(&targets, scope, Target::Query)?;
                        return Err(Diagnostic::error(
                            SqlState::SYNTAX_ERROR,
                            "cursor FOR loop must have only one target variable",
                        )
                        .at_offset(targets[0].0.start)
                        .into());
                    };
                    let open = self.cursor_open(*cursor, scope, true)?;
                    let slot = self.namespace.types.len();
                    self.namespace.types.push(Oid::RECORD);
                    self.namespace
                        .bind(&mut inner, &label, name.name.clone(), slot);
                    let target = IntoTarget {
                        strict: false,
                        slots: vec![slot],
                    };
                    LoopKind::Cursor(target, Box::new(open))
                }
                BlockForSource::Integer {
                    reverse,
                    lower,
                    upper,
                    step,
                } => {
                    let [(span, name)] = targets.as_slice() else {
                        self.query_target(&targets, scope, Target::Query)?;
                        return Err(Diagnostic::error(
                            SqlState::SYNTAX_ERROR,
                            "integer FOR loop must have only one target variable",
                        )
                        .at_offset(targets[0].0.start)
                        .into());
                    };
                    if name.label.is_some() {
                        return Err(Diagnostic::error(
                            SqlState::SYNTAX_ERROR,
                            format!(r#""{}" is not a known variable"#, name.name),
                        )
                        .at_offset(span.start)
                        .into());
                    }
                    let slot = self.namespace.types.len();
                    self.namespace.types.push(Oid::INT4);
                    self.namespace
                        .bind(&mut inner, &label, name.name.clone(), slot);
                    LoopKind::Integer(IntLoop {
                        slot,
                        reverse,
                        lower: self.expression(lower, scope),
                        upper: self.expression(upper, scope),
                        step: step.map(|expr| self.expression(expr, scope)),
                    })
                }
                BlockForSource::Static { reverse, query } => {
                    if let Some(pos) = reverse {
                        return Err(Diagnostic::error(
                            SqlState::SYNTAX_ERROR,
                            "cannot specify REVERSE in query FOR loop",
                        )
                        .at_offset(pos)
                        .into());
                    }
                    let target = self.query_target(&targets, scope, Target::Query)?;
                    LoopKind::Query(target, Query::Static(query))
                }
                BlockForSource::Dynamic { query, using } => {
                    let target = self.query_target(&targets, scope, Target::Execute)?;
                    let query = self.expression(query, scope);
                    let using = using
                        .into_iter()
                        .map(|expr| self.expression(expr, scope))
                        .collect();
                    LoopKind::Query(target, Query::Dynamic { query, using })
                }
            },
        };
        let body = self.statements(spec.body, inner)?;
        self.leave_label(spec.end_label)?;
        Ok(Action::Loop(Box::new(Loop { offset, kind, body })))
    }
}
