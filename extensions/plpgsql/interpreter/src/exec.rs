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
mod expressions;
mod loops;
pub(super) mod query;
mod sets;
use super::compile::{
    Action, Block, Cursor, Expression, IntoTarget, Jump, Program, Scope, Statement,
};
use super::{read::Fetch, Bindings, Destination, QueryResult};
use super::{Datum, Host, Oid, Resolver, SqlState, SqlType};
pub(super) use sets::SetResult;
use sql_error::Diagnostic;
use values::ScalarValue;

pub(super) struct Frame<'p> {
    pub program: &'p Program,
    expressions: Vec<Option<expressions::Bound<'p>>>,
    resolver: Resolver<'p>,
    pub slots: Vec<Datum>,
    pub(super) set: Option<SetResult<'p>>,
    processed: u64,
    return_value: Datum,
    statement_offset: Option<usize>,
    pub(super) current_error: Option<Diagnostic>,
    pub(super) routine_oid: Oid,
    pub(super) images: Option<[super::trigger::Image; 2]>,
}

impl<'p> Frame<'p> {
    // Keep construction small so the frame can be built in its final place.
    #[inline]
    pub(super) fn new(
        program: &'p Program,
        resolver: Resolver<'p>,
        types: &[SqlType],
        args: &[ScalarValue],
    ) -> error::Result<Self> {
        let slots = Self::initial_slots(program, resolver, types, args)?;
        Ok(Self {
            program,
            resolver,
            expressions: Vec::new(),
            slots,
            set: None,
            processed: 0,
            return_value: Datum::Null,
            statement_offset: None,
            current_error: None,
            routine_oid: Oid::INVALID,
            images: None,
        })
    }

    fn initial_slots(
        program: &Program,
        resolver: Resolver<'_>,
        types: &[SqlType],
        args: &[ScalarValue],
    ) -> error::Result<Vec<Datum>> {
        if types.len() != args.len() || types.len() != program.inputs {
            return Err(sql_error::invalid_row());
        }
        let mut slots = Vec::with_capacity(program.namespace.types.len());
        for (ty, value) in types.iter().zip(args) {
            slots.push(Datum::read(resolver, ty.clone(), value.clone())?);
        }
        slots.resize_with(program.namespace.types.len(), || Datum::Null);
        slots[program.found] = Datum::Scalar(Oid::BOOL, ScalarValue::bigint(0));
        Ok(slots)
    }

    pub(super) fn scalar_at(&self, slot: usize) -> Option<&ScalarValue> {
        static NULL: ScalarValue = ScalarValue::NULL;
        match self.slots.get(slot)? {
            Datum::Null => Some(&NULL),
            Datum::Scalar(_, value) => Some(value),
            _ => None,
        }
    }

    pub(super) fn field_index(&self, slot: usize, name: &str) -> Option<usize> {
        let ns = &self.program.namespace;
        match &self.slots[slot] {
            Datum::Row(_, fields) => fields.iter().position(|field| field.name == name),
            Datum::Named(..) | Datum::Null => ns
                .layouts
                .get(&ns.types[slot])?
                .iter()
                .position(|field| field.as_ref().is_some_and(|(n, _)| n == name)),
            _ => None,
        }
    }

    pub(super) fn field(
        &self,
        slot: usize,
        index: usize,
    ) -> error::Result<(&str, &SqlType, &Datum)> {
        let ns = &self.program.namespace;
        if let Datum::Row(_, fields) = &self.slots[slot] {
            let field = fields.get(index).ok_or_else(sql_error::invalid_row)?;
            return Ok((&field.name, &field.ty, &field.value));
        }
        let (name, ty) = ns
            .layouts
            .get(&ns.types[slot])
            .and_then(|layout| layout.get(index))
            .and_then(Option::as_ref)
            .ok_or_else(sql_error::invalid_row)?;
        let item = match &self.slots[slot] {
            Datum::Named(_, fields) => fields.get(index).ok_or_else(sql_error::invalid_row)?,
            Datum::Null => &Datum::Null,
            _ => return Err(sql_error::invalid_row()),
        };
        Ok((name, ty, item))
    }

    pub(super) fn composite_parameter(&self, slot: usize) -> error::Result<ScalarValue> {
        let layout = &self.program.namespace.layouts[&self.program.namespace.types[slot]];
        let mut types = Vec::new();
        let mut values = Vec::new();
        for (index, field) in layout.iter().enumerate() {
            if field.is_some() {
                let (_, ty, value) = self.field(slot, index)?;
                types.push(ty.clone());
                values.push(value.scalar()?);
            }
        }
        Ok(self.resolver.record(values, &types)?)
    }

    fn set_found(&mut self, found: bool) {
        self.slots[self.program.found] =
            Datum::Scalar(Oid::BOOL, ScalarValue::bigint(i64::from(found)));
    }

    fn processed(&mut self, count: u64) {
        self.processed = count;
        self.set_found(count != 0);
    }

    fn assign(&mut self, slot: usize, value: Datum) -> error::Result<()> {
        let mut value = value.cast(self.resolver, self.program.namespace.types[slot])?;
        if let Some(target) = self.program.namespace.declared.get(&slot) {
            value = value.apply_typmod(self.resolver, target)?;
        }
        self.store(slot, value)
    }

    // A converted non-null value can replace a scalar in place. Keep
    // NULL constraints and image tracking in the ordinary store.
    fn store_scalar(&mut self, slot: usize, ty: Oid, value: ScalarValue) -> error::Result<()> {
        if !value.is_null() && self.images.is_none() {
            if let Datum::Scalar(current, old) = &mut self.slots[slot] {
                *current = ty;
                *old = value;
                return Ok(());
            }
        }
        self.store(slot, Datum::from_scalar(ty, value))
    }

    /// Publish the converted value only after checking the target constraint.
    #[inline(always)]
    fn store(&mut self, slot: usize, value: Datum) -> error::Result<()> {
        if matches!(value, Datum::Null) {
            if let Some(name) = self.program.namespace.not_null.get(&slot) {
                return Err(Diagnostic::error(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    format!(
                        r#"null value cannot be assigned to variable "{name}" declared NOT NULL"#
                    ),
                )
                .into());
            }
        }
        if let Some(image) = self.images.as_mut().and_then(|images| images.get_mut(slot)) {
            image.assigned = !matches!(value, Datum::Null);
        }
        self.slots[slot] = value;
        Ok(())
    }
}

impl Datum {
    pub(super) fn apply_typmod(
        self,
        resolver: Resolver<'_>,
        target: &SqlType,
    ) -> error::Result<Self> {
        let Self::Scalar(oid, value) = &self else {
            return Ok(self);
        };
        if target.typmod() < 0 || target.is_domain() {
            return Ok(self);
        }
        let text = if let Some(width) = target.max_chars() {
            let text = resolver.output(value, *oid)?;
            if text.chars().skip(width as usize).any(|c| c != ' ') {
                return Err(Diagnostic::error(
                    SqlState::STRING_DATA_RIGHT_TRUNCATION,
                    format!("value too long for type {}({width})", oid.display_name()),
                )
                .into());
            }
            text
        } else if matches!(*oid, Oid::NUMERIC | Oid::NUMERIC_ARRAY) {
            resolver.output(value, *oid)?
        } else {
            return Ok(self);
        };
        Ok(Self::Scalar(
            *oid,
            resolver.input(text, *oid, target.typmod())?,
        ))
    }
}

struct Evaluated<T = Datum> {
    ty: Oid,
    value: T,
    parameterized: bool,
}

impl Evaluated<ScalarValue> {
    #[inline]
    fn into_datum(self) -> Evaluated {
        Evaluated {
            ty: self.ty,
            value: Datum::from_scalar(self.ty, self.value),
            parameterized: self.parameterized,
        }
    }
}

pub(super) struct Execution<'a> {
    pub host: &'a dyn Host,
    pub frame: Frame<'a>,
    pub signature: &'a str,
}

pub(super) fn annotate(
    host: &dyn Host,
    error: error::Error,
    update: impl FnOnce(&mut Diagnostic),
) -> error::Error {
    match host.diagnostic(error) {
        Ok(mut report) => {
            update(&mut report);
            report.into()
        }
        Err(e) => e,
    }
}

pub(super) fn sql_context(host: &dyn Host, error: error::Error, source: &[u8]) -> error::Error {
    annotate(host, error, |report| {
        let sql = String::from_utf8_lossy(source);
        if let Some(position) = report.position.take() {
            report.internal_query = Some(Box::new(sql_error::InternalQuery { sql: sql.into_owned(), position }));
        } else {
            add_context(report, format!(r#"SQL statement "{}""#, sql.trim_end()));
        }
    })
}

pub(super) use sql_spi::add_context;

// The result belongs to the invocation. Nested statements only forward control.
enum Flow {
    Next,
    Return,
    Jump(Jump),
}

impl Action {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::If { .. } => "IF",
            Self::Cursor(cursor) => match **cursor {
                Cursor::Open(_) => "OPEN",
                Cursor::Fetch { into: Some(_), .. } => "FETCH",
                Cursor::Fetch { into: None, .. } => "MOVE",
                Cursor::Close(_) => "CLOSE",
            },
            Self::Loop(spec) => spec.kind.label(),
            Self::Jump {
                jump: Jump::Exit(_),
                ..
            } => "EXIT",
            Self::Jump { .. } => "CONTINUE",
            Self::Block(_) => "statement block",
            Self::Assign { .. } => "assignment",
            Self::Perform(_) => "PERFORM",
            Self::Diagnostics { stacked: true, .. } => "GET STACKED DIAGNOSTICS",
            Self::Diagnostics { .. } => "GET DIAGNOSTICS",
            Self::Execute { .. } => "EXECUTE",
            Self::Assert { .. } => "ASSERT",
            Self::Raise(_) | Self::Rethrow => "RAISE",
            Self::Return(_) => "RETURN",
            Self::ReturnNext(_) => "RETURN NEXT",
            Self::ReturnQuery(_) => "RETURN QUERY",
            _ => "SQL statement",
        }
    }
}

fn unassigned_record(name: &str) -> error::Error {
    let mut error = Diagnostic::error(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!(r#"record "{name}" is not assigned yet"#),
    );
    error.detail =
        Some("The tuple structure of a not-yet-assigned record is indeterminate.".into());
    error.into()
}

impl Execution<'_> {
    pub(super) fn run(&mut self) -> error::Result<Option<Datum>> {
        match self.block(&self.frame.program.root)? {
            Flow::Next | Flow::Return
                if self.frame.set.is_none() && !self.frame.program.outputs.is_empty() =>
            {
                let program = self.frame.program;
                if let [slot] = program.outputs.as_slice() {
                    return Ok(Some(self.frame.slots[*slot].clone()));
                }
                let fields = program
                    .outputs
                    .iter()
                    .map(|&slot| super::Field {
                        name: program
                            .namespace
                            .parameter_name(slot)
                            .unwrap_or_default()
                            .to_owned(),
                        ty: program
                            .namespace
                            .declared
                            .get(&slot)
                            .cloned()
                            .unwrap_or_else(|| program.namespace.types[slot].sql_type()),
                        value: self.frame.slots[slot].clone(),
                    })
                    .collect();
                Ok(Some(Datum::Row(Oid::RECORD, fields)))
            }
            Flow::Next => Ok(None),
            Flow::Return => Ok(Some(std::mem::replace(&mut self.frame.return_value, Datum::Null))),
            Flow::Jump(_) => Err(sql_error::invalid_row()),
        }
    }

    fn block(&mut self, block: &Block) -> error::Result<Flow> {
        match self.block_body(block)? {
            Flow::Jump(Jump::Exit(target)) if target == block.offset => Ok(Flow::Next),
            flow => Ok(flow),
        }
    }

    fn block_body(&mut self, block: &Block) -> error::Result<Flow> {
        let control = self.host;
        for local in &block.locals {
            control.check()?;
            self.frame.slots[local.slot] = Datum::Null;
            let declaration = self.frame.program.namespace.declared.get(&local.slot);
            if local.default.is_some() || declaration.is_some_and(SqlType::is_domain) {
                let value = match &local.default {
                    Some(default) => self.evaluate(default, local.scope),
                    None => Ok(Datum::Null),
                };
                value.and_then(|value| self.assign(local.slot, value))
                    .map_err(|error| annotate(self.host,error, |report| {
                        add_context(report, format!("PL/pgSQL function {} line {} during statement block local variable initialization",
                            self.signature, local.line));
                    }))?;
            }
        }
        if block.handlers.is_empty() {
            return self.statements(&block.body);
        }
        let mut flow = Flow::Next;
        let result = self.host.subtransaction(&mut || {
            flow = self.statements(&block.body)?;
            Ok(())
        });
        let report = match result {
            Ok(()) => return Ok(flow),
            Err(e) => self.host.diagnostic(e)?,
        };
        let handler = block
            .handlers
            .iter()
            .find(|h| h.conditions.iter().any(|c| c.matches(report.state)));
        let Some(handler) = handler.filter(|_| report.severity == sql_error::Severity::Error)
        else {
            return Err(report.into());
        };
        self.frame.slots[handler.state] = super::diagnostics::text(report.state.code());
        self.frame.slots[handler.message] = super::diagnostics::text(&report.message);
        let previous = self.frame.current_error.replace(report);
        let result = self.statements(&handler.body);
        self.frame.current_error = previous;
        result
    }

    fn statements(&mut self, mut body: &[Statement]) -> error::Result<Flow> {
        let control = self.host;
        loop {
            let Some((stmt, rest)) = body.split_first() else {
                // An empty body can be visited by every loop iteration.
                control.check()?;
                return Ok(Flow::Next);
            };
            // Each statement has a unique position in this function body,
            // including multiple statements written on the same line.
            if self.frame.statement_offset != Some(stmt.offset) {
                control.begin_statement(&stmt.location)?;
                self.frame.statement_offset = Some(stmt.offset);
            } else {
                control.check()?;
            }
            let result = match &stmt.action {
                Action::Assign { slot, path, value, identity } => {
                    self.assign_expression(*slot, *identity, path.as_deref(), value, stmt.scope)
                        .map_err(|error| self.context(error, stmt, stmt.location.label))?;
                    Flow::Next
                }
                Action::If { branches, else_body } => {
                    let mut selected = else_body;
                    for (condition, body) in branches {
                        if self.condition(condition, stmt)? {
                            selected = body;
                            break;
                        }
                    }
                    // The last statement has no continuation in this
                    // block. Let its branch return directly to the caller.
                    if rest.is_empty() {
                        body = selected;
                        continue;
                    }
                    self.statements(selected)?
                }
                _ => self.execute_action(stmt)?,
            };
            if rest.is_empty() || !matches!(result, Flow::Next) {
                return Ok(result);
            }
            body = rest;
        }
    }

    // Compound statements annotate errors at their own site. Ordinary
    // statements use the location of the current action.
    fn execute_action(&mut self, stmt: &Statement) -> error::Result<Flow> {
        Ok(match &stmt.action {
            Action::Block(block) => self.block(block)?,
            Action::Cursor(cursor) => match cursor.as_ref() {
                Cursor::Open(open) => self.with_cursor(open, stmt, None)?,
                _ => {
                    self.cursor_command(cursor, stmt)
                        .map_err(|error| self.context(error, stmt, stmt.location.label))?;
                    Flow::Next
                }
            },
            Action::Loop(spec) => self.run_loop(spec, stmt)?,
            Action::Jump { jump, condition } => match condition {
                Some(expr) if !self.condition(expr, stmt)? => Flow::Next,
                _ => Flow::Jump(*jump),
            },
            Action::Rethrow => {
                if let Some(error) = &self.frame.current_error {
                    return Err(error.clone().into());
                }
                let error = Diagnostic::error(
                    SqlState::STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER,
                    "RAISE without parameters cannot be used outside an exception handler",
                );
                return Err(self.context(error.into(), stmt, "RAISE"));
            }
            _ => self
                .simple_statement(stmt)
                .map_err(|error| self.context(error, stmt, stmt.location.label))?,
        })
    }

    fn condition(&mut self, expr: &Expression, stmt: &Statement) -> error::Result<bool> {
        self.evaluate_boolean(expr, stmt.scope)
            .map_err(|error| self.context(error, stmt, stmt.location.label))
    }

    /// IF, WHILE and ASSERT require a true value. NULL never satisfies the test.
    #[inline]
    pub(super) fn evaluate_boolean(
        &mut self,
        expr: &Expression,
        scope: Scope,
    ) -> error::Result<bool> {
        let datum = match self.try_scalar(expr)? {
            Some(scalar) if scalar.ty == Oid::BOOL => return Self::is_true(&scalar.value),
            Some(scalar) => scalar.into_datum().value,
            None => self.evaluate_unbound(expr, scope)?.value,
        };
        match datum {
            Datum::Null => Ok(false),
            Datum::Scalar(Oid::BOOL, value) => Self::is_true(&value),
            other => Self::is_true(&other.cast(self.host.types(), Oid::BOOL)?.scalar()?),
        }
    }

    fn is_true(value: &ScalarValue) -> error::Result<bool> {
        Ok(value.as_i64().map_err(|_| sql_error::invalid_row())? == Some(1))
    }

    pub(super) fn location(&self, stmt: &Statement, label: &str) -> String {
        format!(
            "PL/pgSQL function {} line {} at {label}",
            self.signature, stmt.location.line
        )
    }

    fn context(&self, error: error::Error, stmt: &Statement, label: &str) -> error::Error {
        annotate(self.host, error, |report| {
            add_context(report, self.location(stmt, label))
        })
    }

    pub(super) fn evaluate(&mut self, expr: &Expression, scope: Scope) -> error::Result<Datum> {
        self.evaluate_typed(expr, scope).map(|result| result.value)
    }

    #[inline]
    fn evaluate_typed(&mut self, expr: &Expression, scope: Scope) -> error::Result<Evaluated> {
        match self.try_scalar(expr)? {
            Some(scalar) => Ok(scalar.into_datum()),
            None => self.evaluate_unbound(expr, scope),
        }
    }

    fn evaluate_unbound(&mut self, expr: &Expression, scope: Scope) -> error::Result<Evaluated> {
        match &expr.variable {
            Some((slot, None)) => Ok(Evaluated {
                ty: self.frame.program.namespace.types[*slot],
                value: self.frame.slots[*slot].clone(),
                parameterized: true,
            }),
            Some((slot, Some(field))) => self.evaluate_field(expr, *slot, field),
            None => self.prepare_expression(expr, scope)
                .map_err(|error| self.expression_error(expr, error)),
        }
    }

    #[inline(never)]
    fn evaluate_field(
        &self,
        expr: &Expression,
        slot: usize,
        field: &str,
    ) -> error::Result<Evaluated> {
        let ns = &self.frame.program.namespace;
        let index = self.frame.field_index(slot, field).ok_or_else(|| {
            let name = ns.parameter_name(slot).unwrap_or("");
            let error = if matches!(self.frame.slots[slot], Datum::Null) && ns.types[slot] == Oid::RECORD {
                unassigned_record(name)
            } else {
                Diagnostic::error(
                    SqlState::UNDEFINED_COLUMN,
                    format!(r#"record "{name}" has no field "{field}""#),
                )
                .into()
            };
            annotate(self.host, error, |d| {
                add_context(
                    d,
                    format!(
                        r#"PL/pgSQL expression "{}""#,
                        String::from_utf8_lossy(
                            expr.sql.strip_prefix(b"SELECT ").unwrap_or(&expr.sql)
                        )
                    ),
                )
            })
        })?;
        let (_, ty, value) = self.frame.field(slot, index)?;
        Ok(Evaluated {
            ty: ty.oid(),
            value: value.clone(),
            parameterized: true,
        })
    }

    #[cold]
    fn expression_error(&self, expr: &Expression, error: error::Error) -> error::Error {
        annotate(self.host, error, |report| {
            let prefix = "SELECT ".len();
            let source = String::from_utf8_lossy(&expr.sql[prefix..]);
            let lhs = expr.assignment.as_deref().unwrap_or("");
            if let Some(position) = report.position.take() {
                report.internal_query = Some(Box::new(sql_error::InternalQuery {
                    sql: format!("{lhs}{source}"),
                    position: position.saturating_sub(prefix).max(1) + lhs.chars().count(),
                }));
            } else if report.state == SqlState::CARDINALITY_VIOLATION
                && report.context.is_none()
            {
                add_context(report, format!("query: {lhs}{source}"));
            }
        })
    }

    fn dynamic_query(
        &mut self,
        query: &Expression,
        using: &[Expression],
        scope: Scope,
    ) -> error::Result<(String, Vec<(SqlType, ScalarValue)>)> {
        let value = self.evaluate(query, scope)?;
        if matches!(value, Datum::Null) {
            return Err(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "query string argument of EXECUTE is null",
            )
            .into());
        }
        let sql = value.display(self.host.types())?;
        let mut parameters = Vec::with_capacity(using.len());
        for arg in using {
            let Evaluated { ty, value, .. } = self.evaluate_typed(arg, scope)?;
            let ty = ty.as_builtin().ok_or_else(sql_error::unsupported)?;
            parameters.push((ty.sql_type(), value.scalar()?));
        }
        Ok((sql, parameters))
    }

    fn extra_check(&self, name: &str) -> Option<sql_error::Severity> {
        super::extra::level(|key| self.host.setting(key), name)
    }

    fn assign(&mut self, slot: usize, value: Datum) -> error::Result<()> {
        let namespace = &self.frame.program.namespace;
        let ty = namespace.types[slot];
        if let Some(declared) = namespace.declared.get(&slot) {
            if declared.is_domain() {
                let value = value.into_domain(self.host, declared)?;
                return self.frame.assign(slot, value);
            }
            if declared.typmod() >= 0 {
                return self.convert_and_assign(slot, ty, value);
            }
        }
        if let Datum::Scalar(from, _) = value {
            let value = if from == ty { value } else { value.assignment(self.host, ty)? };
            return self.frame.store(slot, value);
        }
        self.convert_and_assign(slot, ty, value)
    }

    fn convert_and_assign(&mut self, slot: usize, ty: Oid, value: Datum) -> error::Result<()> {
        let value = match value {
            Datum::Named(oid, values) if ty == Oid::RECORD => {
                let layout = self.host.types().composite_slots(oid)?;
                if layout.len() != values.len() {
                    return Err(sql_error::invalid_row());
                }
                let fields = layout
                    .into_iter()
                    .zip(values)
                    .filter_map(|(column, value)| {
                        column.map(|(name, ty)| super::Field { name, ty, value })
                    })
                    .collect();
                Datum::Row(oid, fields)
            }
            Datum::Scalar(from, _) if from != ty => value.assignment(self.host, ty)?,
            _ => value,
        };
        self.frame.assign(slot, value)
    }

    fn assign_field(&self, value: Datum, target: &SqlType) -> error::Result<Datum> {
        value
            .assignment(self.host, target.oid())?
            .apply_typmod(self.host.types(), target)
    }

    fn assign_row(&mut self, target: &IntoTarget, row: Datum, present: bool) -> error::Result<()> {
        let slots = target.slots.as_slice();
        let named = if let [super::compile::Destination { slot, field: None }] = slots {
            let ty = self.frame.program.namespace.types[*slot];
            if ty == Oid::RECORD {
                return self.frame.assign(*slot, row);
            }
            if self.frame.program.namespace.layouts.contains_key(&ty) {
                Some((*slot, ty, self.host.types().composite_fields(ty)?))
            } else {
                None
            }
        } else {
            None
        };
        let Datum::Row(_, fields) = row else {
            return Err(sql_error::invalid_row());
        };
        let width = named
            .as_ref()
            .map_or(slots.len(), |(_, _, layout)| layout.len());
        if present && fields.len() != width {
            if let Some(severity) = self.extra_check("strict_multi_assignment") {
                super::extra::report(self.host, super::extra::assignment(severity), severity)?;
            }
        }
        let mut values = fields.into_iter().map(|field| field.value);
        if let Some((slot, ty, layout)) = named {
            let mut columns = Vec::with_capacity(layout.len());
            for (name, field_ty) in layout {
                let value = values.next().unwrap_or(Datum::Null);
                let value = self.assign_field(value, &field_ty)?;
                columns.push(super::Field {
                    name,
                    ty: field_ty,
                    value,
                });
            }
            return self.frame.assign(slot, Datum::Row(ty, columns));
        }
        for dest in slots {
            let input = values.next().unwrap_or(Datum::Null);
            if let Some(name) = &dest.field {
                let mut row = self.frame.slots[dest.slot].clone();
                let (field, ty) = self.field_target(dest.slot, name, &mut row)?;
                *field = self.assign_field(input, &ty)?;
                self.frame.assign(dest.slot, row)?;
            } else {
                self.assign(dest.slot, input)?;
            }
        }
        Ok(())
    }

    fn print_strict_params(&self) -> bool {
        self.frame.program.print_strict_params.unwrap_or_else(|| {
            matches!(
                self.host.setting("plpgsql.print_strict_params"),
                Some(sql_spi::Setting::Bool(true))
            )
        })
    }

    fn execute_sql(
        &mut self,
        source: &[u8],
        using: Option<Vec<(SqlType, ScalarValue)>>,
        scope: Scope,
        into: Option<&IntoTarget>,
    ) -> error::Result<()> {
        use sql_spi::{CommandKind, Demand};
        let dynamic = using.is_some();
        let params = using.map_or(Bindings::Locals(&self.frame, scope), Bindings::Using);
        let fetch = if dynamic {
            Fetch::Dynamic
        } else if into.is_some() && self.extra_check("too_many_rows").is_some() {
            Fetch::CheckMany
        } else {
            Fetch::First
        };
        let demand = into.map_or(Demand::Discard, |target| {
            Destination::Into {
                strict: target.strict,
                fetch,
            }
            .demand()
        });
        let names = into.is_some() && self.print_strict_params();
        let output = params
            .bind(self.host, |bind| {
                self.host.execute(source, bind, demand, names)
            })
            .map_err(|error| {
                if into.is_none() {
                    sql_context(self.host, error, source)
                } else {
                    error
                }
            })?;
        let count = output.processed;
        let record_count = |frame: &mut Frame<'_>| {
            frame.processed = count;
            if !dynamic && output.kind != CommandKind::Utility {
                frame.set_found(count != 0);
            }
        };
        let Some(into) = into else {
            record_count(&mut self.frame);
            return Ok(());
        };
        // DML has completed even if assigning its result raises an exception.
        let write = output.kind == CommandKind::Write;
        if write {
            record_count(&mut self.frame);
        }
        // A static DML RETURNING must not silently choose between affected rows.
        let strict = into.strict || (write && !dynamic && count > 1);
        let args = output.arguments;
        super::read::check_cardinality(Destination::Into { strict, fetch }, count).map_err(
            |err| {
                super::diagnostics::strict_detail(
                    self.host.types(),
                    err,
                    &args.names,
                    &args.types,
                    &args.values,
                )
            },
        )?;
        let row = Datum::query_row(self.host.types(), &output.columns, output.row)?;
        if !write {
            record_count(&mut self.frame);
            if !dynamic && count > 1 {
                if let Some(severity) = self.extra_check("too_many_rows") {
                    super::extra::report(self.host, super::read::too_many_rows(), severity)?;
                }
            }
        }
        self.assign_row(into, row, count != 0)
    }

    #[inline(always)]
    fn assign_expression(
        &mut self,
        slot: usize,
        identity: Option<Oid>,
        path: Option<&super::compile::AssignmentPath>,
        expr: &Expression,
        scope: Scope,
    ) -> error::Result<()> {
        if let Some(path) = path {
            let value = self.assign_part(slot, path, expr, scope)?;
            return self.assign_result(slot, expr, value, None);
        }
        if let Some((source, None)) = expr.variable {
            let value = &self.frame.slots[source];
            if matches!(value, Datum::Scalar(ty, _) if Some(*ty) == identity) {
                return self.frame.store(slot, value.clone());
            }
        }
        let finish = |this: &mut Self, result: Evaluated| {
            let prefix = expr.assignment.as_deref().filter(|_| !result.parameterized);
            this.assign_result(slot, expr, result.value, prefix)
        };
        if let Some(result) = self.with_scalar(expr, |this, scalar| {
            if identity == Some(scalar.ty) {
                this.frame.store_scalar(slot, scalar.ty, scalar.value)
            } else {
                finish(this, scalar.into_datum())
            }
        }) {
            return result;
        }
        let result = self.evaluate_unbound(expr, scope)?;
        finish(self, result)
    }

    fn assign_result(
        &mut self,
        slot: usize,
        expr: &Expression,
        value: Datum,
        prefix: Option<&str>,
    ) -> error::Result<()> {
        if matches!(value, Datum::Row(..))
            && self.frame.program.namespace.types[slot]
                .as_builtin()
                .is_none()
        {
            self.assign_row(
                &IntoTarget {
                    slots: vec![super::compile::Destination::variable(slot)],
                    strict: false,
                },
                value,
                true,
            )?;
        } else {
            self.assign(slot, value).map_err(|error| {
                let Some(lhs) = prefix else { return error };
                annotate(self.host, error, |report| {
                    if report.state == SqlState::STRING_DATA_RIGHT_TRUNCATION {
                        let body = String::from_utf8_lossy(&expr.sql[b"SELECT ".len()..]);
                        add_context(
                            report,
                            format!(r#"PL/pgSQL assignment "{lhs}{body}""#),
                        );
                    }
                })
            })?;
        }
        Ok(())
    }

    fn simple_statement(&mut self, stmt: &Statement) -> error::Result<Flow> {
        let scope = stmt.scope;
        match &stmt.action {
            Action::Perform(source) => self.execute_sql(source, None, scope, None)?,
            Action::Sql { source, into } => self.execute_sql(source, None, scope, into.as_ref())?,
            Action::Diagnostics { stacked, items } => {
                use super::diagnostics::{text, Item};
                if *stacked && self.frame.current_error.is_none() {
                    return Err(Diagnostic::error(
                        SqlState::STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER,
                        "GET STACKED DIAGNOSTICS cannot be used outside an exception handler",
                    )
                    .into());
                }
                for (slot, item) in items {
                    let value = match item {
                        Item::Rows => Datum::Scalar(
                            Oid::INT8,
                            ScalarValue::bigint(self.frame.processed as i64),
                        ),
                        Item::Routine => Datum::Scalar(
                            Oid::OID,
                            ScalarValue::bigint(self.frame.routine_oid.0.into()),
                        ),
                        Item::Context => text(&self.host.context()),
                        _ => item.field(
                            self.frame
                                .current_error
                                .as_ref()
                                .ok_or_else(sql_error::invalid_row)?,
                        ),
                    };
                    self.assign(*slot, value)?;
                }
            }
            Action::Raise(spec) => self.raise(spec, stmt)?,
            Action::Assert { condition, message } => {
                self.check_assertion(condition, message.as_ref(), scope)?;
            }
            Action::Execute { query, into, using } => {
                let (sql, parameters) = self.dynamic_query(query, using, scope)?;
                self.execute_sql(sql.as_bytes(), Some(parameters), scope, into.as_ref())?;
            }
            Action::Return(value) => {
                let result = match value {
                    Some(expr) => self.evaluate(expr, scope)?,
                    None => Datum::Null,
                };
                let ty = &self.frame.program.result;
                if matches!(result, Datum::Scalar(..))
                    && (ty.oid() == Oid::RECORD || ty.is_composite())
                {
                    return Err(Diagnostic::error(
                        SqlState::DATATYPE_MISMATCH,
                        "cannot return non-composite value from function returning composite type",
                    )
                    .into());
                }
                self.frame.return_value = result;
                return Ok(Flow::Return);
            }
            Action::ReturnNext(value) => self.return_next(value.as_ref(), scope)?,
            Action::ReturnQuery(query) => self.return_query(query, scope)?,
            Action::Cursor(_)
            | Action::Assign { .. }
            | Action::Block(_)
            | Action::If { .. }
            | Action::Loop(_)
            | Action::Rethrow
            | Action::Jump { .. } => {
                unreachable!()
            }
        }
        Ok(Flow::Next)
    }
}
