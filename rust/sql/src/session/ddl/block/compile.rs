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

mod arrays;
mod cursor;
mod declarations;
mod loops;
use catalog::{Oid, Resolver};
pub(super) use cursor::{Cursor, Open, Source};
pub(super) use loops::{IntLoop, Jump, Loop, LoopKind, Query};
use parser::{BlockAction, BlockExpr, BlockStatement};
use sql_error::{Diagnostic, SqlState};
use sql_types::SqlType;
use std::{collections::BTreeSet, rc::Rc};

pub(super) type Scope = Option<usize>;

struct Binding {
    parent: Scope,
    label: Option<Rc<str>>,
    name: String,
    slot: usize,
}

#[derive(Default)]
pub(super) struct Namespace {
    bindings: Vec<Binding>,
    refnames: Vec<Option<usize>>,
    pub types: Vec<Oid>,
    pub cursors: std::collections::BTreeMap<usize, cursor::Definition>,
    pub constants: BTreeSet<usize>,
    pub(super) declared: std::collections::BTreeMap<usize, SqlType>,
    pub(super) layouts: std::collections::BTreeMap<Oid, Vec<Option<(String, SqlType)>>>,
    has_aliases: bool,
    pub(super) shadows: Vec<(String, usize)>,
    pub not_null: std::collections::BTreeMap<usize, String>,
}

impl Namespace {
    fn bind(&mut self, scope: &mut Scope, label: &Option<Rc<str>>, name: String, slot: usize) {
        self.bind_alias(scope, label, name, slot);
        self.refnames.resize(self.types.len(), None);
        self.refnames[slot] = *scope;
    }

    fn bind_alias(&mut self, scope: &mut Scope, label: &Option<Rc<str>>, name: String, slot: usize) {
        self.bindings.push(Binding {
            parent: *scope,
            label: label.clone(),
            name,
            slot,
        });
        *scope = Some(self.bindings.len() - 1);
    }

    pub(super) fn parameter_ref(&self, slot: usize) -> Option<(usize, &str)> {
        let index = self.refnames.get(slot).copied().flatten()?;
        Some((index, &self.bindings[index].name))
    }

    pub(super) fn parameter_name(&self, slot: usize) -> Option<&str> {
        self.parameter_ref(slot).map(|(_, name)| name)
    }

    pub(super) fn lookup(
        &self,
        mut scope: Scope,
        label: Option<&str>,
        name: &str,
    ) -> Option<usize> {
        while let Some(index) = scope {
            let binding = &self.bindings[index];
            if binding.name == name && (label.is_none() || binding.label.as_deref() == label) {
                return Some(binding.slot);
            }
            scope = binding.parent;
        }
        None
    }
}

pub(in crate::session::ddl) struct ReturnSpec<'a> {
    pub ty: Oid,
    pub returns_set: bool,
    pub outputs: &'a [(String, Oid)],
    pub bindings: &'a [query::PlOutput],
}

pub(in crate::session::ddl) struct Program {
    pub(super) namespace: Namespace,
    pub(super) found: usize,
    pub(super) inputs: usize,
    pub(super) outputs: Vec<usize>,
    pub(super) result: SqlType,
    pub print_strict_params: Option<bool>,
    pub variable_conflict: Option<parser::VariableConflict>,
    pub(super) root: Block,
}

pub(super) struct Block {
    pub offset: usize,
    pub locals: Vec<Local>,
    pub body: Vec<Statement>,
    pub handlers: Vec<Handler>,
}

pub(super) struct Handler {
    pub state: usize,
    pub message: usize,
    pub conditions: Vec<super::diagnostics::Condition>,
    pub body: Vec<Statement>,
}

pub(super) struct Local {
    pub line: usize,
    pub scope: Scope,
    pub slot: usize,
    pub default: Option<Expression>,
}

pub(super) struct Expression {
    pub assignment: Option<Box<str>>,
    pub row: Option<Vec<bool>>,
    pub sql: Vec<u8>,
    pub variable: Option<(usize, Option<String>)>,
}

pub(super) struct Statement {
    pub line: usize,
    pub scope: Scope,
    pub action: Action,
}

pub(super) struct IntoTarget {
    pub strict: bool,
    pub slots: Vec<usize>,
}

pub(super) struct AssignmentPath {
    pub field: Option<String>,
    pub indices: Vec<ArrayIndex>,
    pub subquery: bool,
    pub unknown_literal: bool,
}

pub(super) struct ArrayIndex {
    pub offset: usize,
    pub unknown_literal: bool,
    pub expr: Expression,
}

pub(super) struct Foreach {
    pub target: IntoTarget,
    pub slice: usize,
    pub array: Expression,
}

pub(super) enum Action {
    Cursor(Box<Cursor>),
    Loop(Box<Loop>),
    Jump {
        jump: Jump,
        condition: Option<Expression>,
    },
    Perform(Vec<u8>),
    Diagnostics {
        stacked: bool,
        items: Vec<(usize, super::diagnostics::Item)>,
    },
    Block(Block),
    If {
        condition: Expression,
        then_body: Vec<Statement>,
        else_body: Vec<Statement>,
    },
    Assign {
        slot: usize,
        path: Option<Box<AssignmentPath>>,
        value: Expression,
    },
    Read {
        into: IntoTarget,
        query: Vec<u8>,
    },
    Raise(Box<super::raise::Raise>),
    Rethrow,
    Assert {
        condition: Expression,
        message: Option<Expression>,
    },
    Utility(Vec<u8>),
    Execute {
        query: Expression,
        into: Option<IntoTarget>,
        using: Vec<Expression>,
    },
    Write(Vec<u8>),
    Returning {
        source: Vec<u8>,
        into: IntoTarget,
    },
    ReturnNext(Option<Expression>),
    ReturnQuery(Query),
    Return(Option<Expression>),
    Null,
}

struct Compiler<'a, 'b, 'c> {
    resolver: Resolver<'b, 'c>,
    source: &'a [u8],
    name: &'a str,
    result: Oid,
    returns_set: bool,
    has_outputs: bool,
    namespace: Namespace,
    lines: Vec<usize>,
    labels: Vec<loops::Label>,
}

pub(in crate::session::ddl) struct StoredProjection<'a> {
    pub sql: std::borrow::Cow<'a, [u8]>,
    pub notices: Vec<query::FunctionNotice>,
    pub assertions: Vec<(&'a [u8], Option<&'a [u8]>)>,
}

impl Program {
    pub(in crate::session::ddl) fn compile(
        resolver: Resolver<'_, '_>,
        source: &[u8],
        name: &str,
        names: &[String],
        types: &[SqlType],
        result: Oid,
        returns_set: bool,
    ) -> error::Result<Self> {
        Self::compile_function(
            resolver,
            source,
            name,
            names,
            types,
            ReturnSpec {
                ty: result,
                returns_set,
                outputs: &[],
                bindings: &[],
            },
        )
    }

    pub(in crate::session::ddl) fn compile_function(
        resolver: Resolver<'_, '_>,
        source: &[u8],
        name: &str,
        names: &[String],
        types: &[SqlType],
        spec: ReturnSpec<'_>,
    ) -> error::Result<Self> {
        let block = parser::anonymous_block(source, super::stack_bounds()).map_err(|failure| {
            let offset = failure.diagnostic.span.start;
            if failure.kind == parser::ParseErrorKind::StackLimit {
                return Diagnostic::error(SqlState::STATEMENT_TOO_COMPLEX, failure.message)
                    .at_offset(offset);
            }
            let error = failure.diagnostic;
            let span = error.span;
            let message = if span.start == source.len() {
                "syntax error at end of input".into()
            } else {
                let token = String::from_utf8_lossy(&source[span.start..span.end]);
                format!(r#"{} at or near "{token}""#, error.detail)
            };
            Diagnostic::error(SqlState::SYNTAX_ERROR, message).at_offset(span.start)
        })?;
        let mut namespace = Namespace::default();
        let mut scope = None;
        let label = Some(Rc::from(name));
        let result = spec.ty;
        let mut outputs = Vec::with_capacity(spec.outputs.len());
        namespace.types.extend(types.iter().map(SqlType::oid));
        let mut input = 0;
        let mut output = 0;
        let count =
            types.len() + spec.outputs.len() - spec.bindings.iter().filter(|b| b.inout).count();
        for position in 0..count {
            let binding = spec.bindings.get(output);
            let is_output = binding.map_or(position >= types.len(), |b| b.position == position);
            let (slot, name) = if is_output && !binding.is_some_and(|b| b.inout) {
                let (name, ty) = spec
                    .outputs
                    .get(output)
                    .ok_or_else(sql_error::invalid_row)?;
                let slot = namespace.types.len();
                namespace.types.push(*ty);
                (slot, name.as_str())
            } else {
                let slot = input;
                input += 1;
                if slot >= types.len() {
                    return Err(sql_error::invalid_row());
                }
                (slot, names.get(slot).map_or("", String::as_str))
            };
            if is_output {
                outputs.push(slot);
                output += 1;
            }
            if result != Oid::TRIGGER {
                let positional = format!("${}", position + 1);
                if name.is_empty() {
                    namespace.bind(&mut scope, &label, positional, slot);
                } else {
                    namespace.bind_alias(&mut scope, &label, positional, slot);
                }
            }
            if !name.is_empty() {
                namespace.bind(&mut scope, &label, name.to_owned(), slot);
            }
        }
        if output != spec.outputs.len() || input != types.len() {
            return Err(sql_error::invalid_row());
        }
        let found = namespace.types.len();
        namespace.types.push(Oid::BOOL);
        namespace.bind(&mut scope, &label, "found".into(), found);
        let mut compiler = Compiler {
            resolver,
            source,
            name,
            result,
            returns_set: spec.returns_set,
            has_outputs: !outputs.is_empty(),
            namespace,
            labels: Vec::new(),
            lines: source
                .iter()
                .enumerate()
                .filter_map(|(i, &ch)| (ch == b'\n').then_some(i))
                .collect(),
        };
        let print_strict_params = block.print_strict_params;
        let variable_conflict = block.variable_conflict;
        let root = compiler.block(block, scope)?;
        let ns = &mut compiler.namespace;
        for (slot, &oid) in ns.types.iter().enumerate() {
            if !oid.is_builtin() && resolver.range_subtype(oid)?.is_some() {
                ns.declared.insert(slot, resolver.resolve_type(oid, -1, Oid::INVALID)?);
            } else if oid.as_builtin().is_none() && !ns.layouts.contains_key(&oid) {
                match resolver.composite_slots(oid) {
                    Ok(slots) => {
                        ns.layouts.insert(oid, slots);
                    }
                    Err(catalog::Error::WrongObjectType) => (),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(Self {
            namespace: compiler.namespace,
            print_strict_params,
            variable_conflict,
            result: resolver.function_type(result)?,
            found,
            inputs: types.len(),
            outputs,
            root,
        })
    }

    pub(in crate::session::ddl) fn stored_expression(
        &self,
    ) -> Option<StoredProjection<'_>> {
        if self.namespace.has_aliases
            || !self.root.locals.is_empty()
            || !self.root.handlers.is_empty()
        {
            return None;
        }
        let (last, prior) = self.root.body.split_last()?;
        let Action::Return(Some(expr)) = &last.action else {
            return None;
        };
        let mut notices = Vec::new();
        let mut assertions = Vec::new();
        for statement in prior {
            match &statement.action {
                Action::Raise(spec) => notices.push(spec.stored_notice(self.found)?),
                Action::Assert { condition, message } if notices.is_empty() => {
                    assertions.push((condition.sql.as_slice(), message.as_ref().map(|m| m.sql.as_slice())));
                }
                _ => return None,
            }
        }
        let sql = match (&expr.row, expr.sql.strip_prefix(b"SELECT ")) {
            (Some(_), Some(fields)) => {
                std::borrow::Cow::Owned([b"SELECT ROW(".as_slice(), fields, b")"].concat())
            }
            _ => std::borrow::Cow::Borrowed(expr.sql.as_slice()),
        };
        Some(StoredProjection { sql, notices, assertions })
    }
}

impl Compiler<'_, '_, '_> {
    fn line(&self, offset: usize) -> usize {
        self.lines.partition_point(|&pos| pos < offset) + 1
    }

    fn variable_type(&self, schema: Option<&str>, name: &str, offset: usize) -> error::Result<Oid> {
        self.resolver.type_oid(schema, name)?.ok_or_else(|| {
            Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!(r#"type "{name}" does not exist"#),
            )
            .at_offset(offset)
            .into()
        })
    }

    fn block(&mut self, block: parser::Block, mut scope: Scope) -> error::Result<Block> {
        let label = block.label.map(Rc::from);
        self.enter_label(block.offset, &label, false);
        let locals = self.declarations(block.declarations, &mut scope, &label)?;
        let body = self.statements(block.body, scope)?;
        let mut handlers = Vec::new();
        if !block.handlers.is_empty() {
            let mut implicit = |name: &str| {
                let slot = self.namespace.types.len();
                self.namespace.types.push(Oid::TEXT);
                self.namespace.constants.insert(slot);
                self.namespace.bind(&mut scope, &label, name.into(), slot);
                slot
            };
            let state = implicit("sqlstate");
            let message = implicit("sqlerrm");
            for handler in block.handlers {
                let mut conditions = Vec::new();
                for condition in handler.conditions {
                    super::diagnostics::conditions(
                        &mut conditions,
                        &condition.value,
                        condition.code,
                        condition.offset,
                        self.name,
                        self.line(condition.offset),
                    )?;
                }
                handlers.push(Handler {
                    state,
                    message,
                    conditions,
                    body: self.statements(handler.body, scope)?,
                });
            }
        }
        self.leave_label(block.end_label)?;
        Ok(Block {
            offset: block.offset,
            locals,
            body,
            handlers,
        })
    }

    fn expression(&self, expr: BlockExpr, scope: Scope) -> Expression {
        let variable = expr.reference.and_then(|path| {
            if let Some(slot) = self
                .namespace
                .lookup(scope, path.label.as_deref(), &path.name)
            {
                return Some((slot, None));
            }
            let slot = self.namespace.lookup(scope, None, path.label.as_deref()?)?;
            let ty = self.namespace.types[slot];
            (ty == Oid::RECORD || ty.as_builtin().is_none()).then_some((slot, Some(path.name)))
        });
        let mut sql = b"SELECT ".to_vec();
        let row = if let Some(fields) = expr.row {
            let mut unknown = Vec::with_capacity(fields.len());
            for (span, flag) in fields {
                if !unknown.is_empty() {
                    sql.push(b',');
                }
                sql.extend_from_slice(&self.source[span.start..span.end]);
                unknown.push(flag);
            }
            Some(unknown)
        } else {
            sql.extend_from_slice(self.source[expr.span.start..expr.span.end].trim_ascii_end());
            None
        };
        Expression {
            assignment: None,
            sql,
            row,
            variable,
        }
    }

    fn statements(
        &mut self,
        body: Vec<BlockStatement>,
        scope: Scope,
    ) -> error::Result<Vec<Statement>> {
        let mut statements = Vec::with_capacity(body.len());
        for statement in body {
            let offset = match &statement.action {
                BlockAction::Loop(spec) => spec.offset,
                _ => statement.offset,
            };
            let line = self.line(offset);
            let target = |label: Option<&str>, name: &str| -> error::Result<usize> {
                let slot = self.namespace.lookup(scope, label, name).ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::SYNTAX_ERROR,
                        format!(r#""{name}" is not a known variable"#),
                    )
                    .at_offset(offset)
                })?;
                self.namespace.check_assignable(slot, offset)?;
                Ok(slot)
            };
            let destination = |into: parser::BlockInto| -> error::Result<IntoTarget> {
                let slots = into
                    .targets
                    .iter()
                    .map(|n| target(n.label.as_deref(), &n.name))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(IntoTarget {
                    strict: into.strict,
                    slots,
                })
            };
            let action = match statement.action {
                BlockAction::Cursor(action) => {
                    Action::Cursor(Box::new(self.cursor_action(*action, scope, offset)?))
                }
                BlockAction::Diagnostics { stacked, items } => {
                    let mut fields = Vec::new();
                    for (name, kind, target_offset) in items {
                        let slot = target(name.label.as_deref(), &name.name)?;
                        if self.namespace.types[slot] == Oid::RECORD
                            || self.namespace.types[slot].as_builtin().is_none()
                        {
                            return Err(Diagnostic::error(
                                SqlState::SYNTAX_ERROR,
                                format!(r#""{}" is not a scalar variable"#, name.name),
                            )
                            .at_offset(target_offset)
                            .into());
                        }
                        fields.push((
                            slot,
                            super::diagnostics::Item::parse(&kind, stacked, offset)?,
                        ));
                    }
                    Action::Diagnostics {
                        stacked,
                        items: fields,
                    }
                }
                BlockAction::Perform(sql) => Action::Perform(sql),
                BlockAction::Loop(spec) => self.compile_loop(*spec, offset, scope)?,
                BlockAction::Exit {
                    is_exit,
                    label,
                    condition,
                } => Action::Jump {
                    jump: self.jump(is_exit, label, offset)?,
                    condition: condition.map(|expr| self.expression(expr, scope)),
                },
                BlockAction::Block(block) => Action::Block(self.block(block, scope)?),
                BlockAction::If {
                    condition,
                    then_body,
                    else_body,
                } => Action::If {
                    condition: self.expression(condition, scope),
                    then_body: self.statements(then_body, scope)?,
                    else_body: self.statements(else_body, scope)?,
                },
                BlockAction::Assign {
                    name,
                    subscripts,
                    value,
                } => {
                    let (slot, field) = match name.label.as_deref() {
                        Some(label)
                            if self
                                .namespace
                                .lookup(scope, Some(label), &name.name)
                                .is_none() =>
                        {
                            let slot = self
                                .namespace
                                .lookup(scope, None, label)
                                .filter(|&slot| {
                                    let ty = self.namespace.types[slot];
                                    ty == Oid::RECORD || ty.as_builtin().is_none()
                                })
                                .ok_or_else(|| {
                                    Diagnostic::error(
                                        SqlState::SYNTAX_ERROR,
                                        format!(
                                            r#""{label}.{}" is not a known variable"#,
                                            name.name
                                        ),
                                    )
                                    .at_offset(offset)
                                })?;
                            self.namespace.check_assignable(slot, offset)?;
                            (slot, Some(name.name))
                        }
                        label => (target(label, &name.name)?, None),
                    };
                    let path = self.path(offset, field, subscripts, &value, scope);
                    let lhs = std::str::from_utf8(&self.source[offset..value.expr.span.start])?;
                    let mut value = self.expression(value.expr, scope);
                    value.assignment = Some(lhs.into());
                    Action::Assign { slot, path, value }
                }
                BlockAction::Read { into, query } => Action::Read {
                    into: destination(into)?,
                    query,
                },
                BlockAction::Raise {
                    level,
                    source,
                    options,
                } => {
                    let spec =
                        super::raise::Raise::compile(level, source, options, self.source, |expr| {
                            self.expression(expr, scope)
                        })
                        .map_err(|error| {
                            match error.downcast::<Diagnostic>() {
                                Ok(mut report) => {
                                    report.context = Some(format!(
                                        r#"compilation of PL/pgSQL function "{}" near line {line}"#,
                                        self.name
                                    ));
                                    report.into()
                                }
                                Err(error) => error,
                            }
                        })?;
                    Action::Raise(Box::new(spec))
                }
                BlockAction::Rethrow => Action::Rethrow,
                BlockAction::Assert { condition, message } => Action::Assert {
                    condition: self.expression(condition, scope),
                    message: message.map(|expr| self.expression(expr, scope)),
                },
                BlockAction::Utility(sql) => Action::Utility(sql),
                BlockAction::Execute { query, into, using } => Action::Execute {
                    query: self.expression(query, scope),
                    into: into.map(destination).transpose()?,
                    using: using
                        .into_iter()
                        .map(|v| self.expression(v, scope))
                        .collect(),
                },
                BlockAction::Write(sql) => Action::Write(sql),
                BlockAction::Returning { source, into } => Action::Returning {
                    source,
                    into: destination(into)?,
                },
                BlockAction::ReturnNext(value) => {
                    if !self.returns_set {
                        return Err(Diagnostic::error(
                            SqlState::DATATYPE_MISMATCH,
                            "cannot use RETURN NEXT in a non-SETOF function",
                        )
                        .at_offset(offset)
                        .into());
                    }
                    match (&value, self.has_outputs) {
                        (Some(expr), true) => return Err(Diagnostic::error(
                            SqlState::DATATYPE_MISMATCH,
                            "RETURN NEXT cannot have a parameter in function with OUT parameters",
                        )
                        .at_offset(expr.span.start)
                        .into()),
                        (None, false) => {
                            return Err(Diagnostic::error(
                                SqlState::SYNTAX_ERROR,
                                "missing expression at or near \";\"",
                            )
                            .at_offset(statement.end)
                            .into())
                        }
                        _ => (),
                    }
                    Action::ReturnNext(value.map(|expr| self.expression(expr, scope)))
                }
                BlockAction::ReturnQuery(_) | BlockAction::ReturnQueryExecute { .. }
                    if !self.returns_set =>
                {
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "cannot use RETURN QUERY in a non-SETOF function",
                    )
                    .at_offset(offset)
                    .into());
                }
                BlockAction::ReturnQuery(sql) => Action::ReturnQuery(Query::Static(sql)),
                BlockAction::ReturnQueryExecute { query, using } => {
                    Action::ReturnQuery(Query::Dynamic {
                        query: self.expression(query, scope),
                        using: using
                            .into_iter()
                            .map(|v| self.expression(v, scope))
                            .collect(),
                    })
                }
                BlockAction::Return(value) => {
                    match (&value, self.result) {
                        (Some(expr), ty) if ty == Oid::VOID || self.returns_set => {
                            let kind = if self.result == Oid::VOID {
                                "void"
                            } else {
                                "set"
                            };
                            let mut error = Diagnostic::error(
                                SqlState::DATATYPE_MISMATCH,
                                format!(
                                    "RETURN cannot have a parameter in function returning {kind}"
                                ),
                            );
                            if self.returns_set {
                                error.hint = Some("Use RETURN NEXT or RETURN QUERY.".into());
                            }
                            return Err(error.at_offset(expr.span.start).into());
                        }
                        (Some(expr), _) if self.has_outputs => {
                            return Err(Diagnostic::error(
                                SqlState::DATATYPE_MISMATCH,
                                "RETURN cannot have a parameter in function with OUT parameters",
                            )
                            .at_offset(expr.span.start)
                            .into())
                        }
                        (None, ty) if ty != Oid::VOID && !self.returns_set && !self.has_outputs => {
                            return Err(Diagnostic::error(
                                SqlState::SYNTAX_ERROR,
                                "missing expression at or near \";\"",
                            )
                            .at_offset(statement.end)
                            .into());
                        }
                        _ => (),
                    }
                    Action::Return(value.map(|expr| self.expression(expr, scope)))
                }
                BlockAction::Null => Action::Null,
            };
            statements.push(Statement {
                line,
                scope,
                action,
            });
        }
        Ok(statements)
    }
}
