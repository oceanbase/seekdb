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
mod loops;
pub(super) mod query;
mod sets;
use super::compile::{
    Action, Block, Cursor, Expression, IntoTarget, Jump, Program, Scope, Statement,
};
use super::{params::CaseOperand, read::Fetch, Bindings, Destination, QueryResult};
use super::{Datum, Host, Oid, Resolver, SqlState, SqlType};
pub(super) use sets::SetResult;
use sql_error::Diagnostic;
use values::ScalarValue;

pub(super) struct Frame<'p> {
    pub program: &'p Program,
    resolver: Resolver<'p>,
    pub slots: Vec<Datum>,
    pub(super) set: Option<SetResult<'p>>,
    processed: u64,
    pub(super) current_error: Option<Diagnostic>,
    pub(super) routine_oid: Oid,
    pub(super) images: Option<[super::trigger::Image; 2]>,
}

impl<'p> Frame<'p> {
    pub(super) fn new(
        program: &'p Program,
        resolver: Resolver<'p>,
        types: &[SqlType],
        args: &[ScalarValue],
    ) -> error::Result<Self> {
        if types.len() != args.len() || types.len() != program.inputs {
            return Err(sql_error::invalid_row());
        }
        let mut slots = vec![Datum::Null; program.namespace.types.len()];
        for (slot, (ty, value)) in types.iter().zip(args).enumerate() {
            slots[slot] = Datum::read(resolver, ty.clone(), value.clone())?;
        }
        slots[program.found] = Datum::Scalar(Oid::BOOL, ScalarValue::bigint(0));
        Ok(Self {
            program,
            resolver,
            slots,
            set: None,
            processed: 0,
            current_error: None,
            routine_oid: Oid::INVALID,
            images: None,
        })
    }

    pub(super) fn field_index(&self, slot: usize, name: &str) -> Option<usize> {
        let ns = &self.program.namespace;
        match &self.slots[slot] {
            Datum::Row(_, fields) => fields.iter().position(|field| field.name == name),
            Datum::Named(_, _, layout) => layout
                .iter()
                .position(|slot| slot.as_ref().is_some_and(|(n, _)| n == name)),
            Datum::Null => ns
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
        let (layout, item) = match &self.slots[slot] {
            Datum::Named(_, fields, layout) => (
                layout,
                fields.get(index).ok_or_else(sql_error::invalid_row)?,
            ),
            Datum::Null => (
                ns.layouts
                    .get(&ns.types[slot])
                    .ok_or_else(sql_error::invalid_row)?,
                &Datum::Null,
            ),
            _ => return Err(sql_error::invalid_row()),
        };
        let (name, ty) = layout
            .get(index)
            .and_then(Option::as_ref)
            .ok_or_else(sql_error::invalid_row)?;
        Ok((name, ty, item))
    }

    pub(super) fn composite_parameter(&self, slot: usize) -> error::Result<ScalarValue> {
        let mut types = Vec::new();
        let mut values = Vec::new();
        for (_, ty, value) in self.slots[slot].fields(self.resolver)? {
            values.push(value.clone().return_value(self.resolver, ty.oid())?);
            types.push(ty);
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

struct Evaluated {
    ty: Oid,
    value: Datum,
    parameterized: bool,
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

enum Flow {
    Next,
    Return(Datum),
    Jump(Jump),
}

impl Action {
    fn label(&self) -> &'static str {
        match self {
            Self::Transaction { commit: true, .. } => "COMMIT",
            Self::Transaction { commit: false, .. } => "ROLLBACK",
            Self::If { .. } => "IF",
            Self::Case { .. } => "CASE",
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
    pub(super) fn run(mut self) -> error::Result<Option<Datum>> {
        let flow = self.block(&self.frame.program.root)?;
        if let Some(result) = &self.frame.set {
            result
                .layouts
                .validate(|oid| self.host.types().composite_slots(oid))?;
        }
        match flow {
            Flow::Next | Flow::Return(_)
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
            Flow::Return(value) => Ok(Some(value)),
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

    fn statements(&mut self, body: &[Statement]) -> error::Result<Flow> {
        let control = self.host;
        for stmt in body {
            control.check()?;
            self.host.location(stmt.line, stmt.action.label());
            let result = match &stmt.action {
                Action::Block(block) => self.block(block)?,
                Action::Cursor(cursor) => match cursor.as_ref() {
                    Cursor::Open(open) => self.with_cursor(open, stmt, None)?,
                    _ => {
                        self.cursor_command(cursor, stmt)
                            .map_err(|error| self.context(error, stmt, stmt.action.label()))?;
                        Flow::Next
                    }
                },
                Action::If { branches, else_body } => {
                    let selected = self.select_branch(stmt, None, branches, Some(else_body))?;
                    self.statements(selected)?
                }
                Action::Case { operand, branches, else_body } => {
                    let selected = self.select_branch(
                        stmt, operand.as_ref(), branches, else_body.as_deref(),
                    )?;
                    self.statements(selected)?
                }
                Action::Loop(spec) => self.run_loop(spec, stmt)?,
                Action::Jump { jump, condition } => {
                    if let Some(condition) = condition {
                        if !self.condition(condition, stmt)? {
                            continue;
                        }
                    }
                    Flow::Jump(*jump)
                }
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
                    .statement(stmt)
                    .map_err(|error| self.context(error, stmt, stmt.action.label()))?,
            };
            if !matches!(result, Flow::Next) {
                return Ok(result);
            }
        }
        Ok(Flow::Next)
    }

    fn select_branch<'a>(
        &self,
        stmt: &Statement,
        operand: Option<&(String, Expression)>,
        branches: &'a [(Expression, Vec<Statement>)],
        else_body: Option<&'a [Statement]>,
    ) -> error::Result<&'a [Statement]> {
        let operand = operand
            .map(|(name, expr)| -> error::Result<_> {
                let result = self.evaluate_typed(expr, stmt.scope)?;
                Ok(CaseOperand {
                    name,
                    ty: self.host.types().function_type(result.ty)?,
                    value: result.value.scalar()?,
                })
            })
            .transpose()
            .map_err(|error| self.context(error, stmt, stmt.action.label()))?;
        for (condition, body) in branches {
            if self.condition_with_operand(condition, stmt, operand.as_ref())? {
                return Ok(body);
            }
        }
        else_body.ok_or_else(|| {
            let mut error = Diagnostic::error(SqlState::CASE_NOT_FOUND, "case not found");
            error.hint = Some("CASE statement is missing ELSE part.".into());
            self.context(error.into(), stmt, stmt.action.label())
        })
    }

    fn condition(&self, expr: &Expression, stmt: &Statement) -> error::Result<bool> {
        self.condition_with_operand(expr, stmt, None)
    }

    fn condition_with_operand(
        &self,
        expr: &Expression,
        stmt: &Statement,
        operand: Option<&CaseOperand<'_>>,
    ) -> error::Result<bool> {
        let bindings = match operand {
            Some(value) => Bindings::Case(&self.frame, stmt.scope, value),
            None => Bindings::Locals(&self.frame, stmt.scope),
        };
        self.evaluate_bound(expr, bindings)
            .and_then(|result| result.value.cast(self.host.types(), Oid::BOOL))
            .and_then(|value| {
                Ok(value
                    .scalar()?
                    .as_i64()
                    .map_err(|_| sql_error::invalid_row())?
                    == Some(1))
            })
            .map_err(|error| self.context(error, stmt, stmt.action.label()))
    }

    pub(super) fn location(&self, stmt: &Statement, label: &str) -> String {
        format!(
            "PL/pgSQL function {} line {} at {label}",
            self.signature, stmt.line
        )
    }

    fn context(&self, error: error::Error, stmt: &Statement, label: &str) -> error::Error {
        annotate(self.host, error, |report| {
            let context = if report.state == SqlState::DATUM_VERSION_MISMATCH
                && matches!(stmt.action, Action::Return(_))
                && report.context.is_none()
            {
                let stage = if self.frame.images.is_some() {
                    "during function exit"
                } else {
                    "while casting return value to function's return type"
                };
                format!("PL/pgSQL function {} {stage}", self.signature)
            } else {
                self.location(stmt, label)
            };
            add_context(report, context)
        })
    }

    pub(super) fn evaluate(&mut self, expr: &Expression, scope: Scope) -> error::Result<Datum> {
        self.evaluate_typed(expr, scope).map(|result| result.value)
    }

    fn evaluate_typed(&self, expr: &Expression, scope: Scope) -> error::Result<Evaluated> {
        self.evaluate_bound(expr, Bindings::Locals(&self.frame, scope))
    }

    fn evaluate_bound(&self, expr: &Expression, bindings: Bindings<'_, '_>) -> error::Result<Evaluated> {
        if let Some((slot, field)) = &expr.variable {
            let value = &self.frame.slots[*slot];
            let Some(field) = field else {
                return Ok(Evaluated {
                    ty: self.frame.program.namespace.types[*slot],
                    value: value.clone(),
                    parameterized: true,
                });
            };
            let ns = &self.frame.program.namespace;
            let index = self.frame.field_index(*slot, field).ok_or_else(|| {
                let name = ns.parameter_name(*slot).unwrap_or("");
                let error = if matches!(value, Datum::Null) && ns.types[*slot] == Oid::RECORD {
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
            let (_, ty, value) = self.frame.field(*slot, index)?;
            return Ok(Evaluated {
                ty: ty.oid(),
                value: value.clone().expression(self.host.types(), ty.clone())?,
                parameterized: true,
            });
        }

        self.block_query(
            &expr.sql,
            match &expr.row {
                Some(flags) => Destination::Row(flags),
                None => Destination::Expression(expr.assignment.as_deref()),
            },
            bindings,
        )
        .and_then(
            |QueryResult {
                 row, parameterized, ..
             }| {
                if expr.row.is_some() {
                    return Ok(Evaluated {
                        ty: Oid::RECORD,
                        value: row,
                        parameterized,
                    });
                }
                let Datum::Row(_, fields) = row else {
                    return Err(sql_error::invalid_row());
                };
                let [field] = <[_; 1]>::try_from(fields).map_err(|_| sql_error::unsupported())?;
                Ok(Evaluated {
                    ty: field.ty.oid(),
                    value: field.value.expression(self.host.types(), field.ty)?,
                    parameterized,
                })
            },
        )
        .map_err(|error| {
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
        let value = if let Some(domain) = namespace.declared.get(&slot).filter(|ty| ty.is_domain())
        {
            value.into_domain(self.host, domain)?
        } else {
            value.assignment(self.host, ty)?
        };
        if let Datum::Named(oid, _, source) = &value {
            if ty == *oid {
                let current;
                let target = match &self.frame.slots[slot] {
                    Datum::Named(_, _, saved) if saved == source => saved,
                    previous => {
                        current = self.host.types().composite_slots(ty)?;
                        match previous {
                            Datum::Named(_, _, saved)
                                if sql_spi::RecordLayouts::check(saved, &current).is_err() => saved,
                            _ => &current,
                        }
                    }
                };
                if sql_spi::RecordLayouts::check(source, target).is_err() {
                    let mut error = Diagnostic::error(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "assigned value is incompatible with the variable's type",
                    );
                    error.detail = Some("A variable can retain the type definition established when it was first used.".into());
                    return Err(error.into());
                }
            }
        }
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
                Some((*slot, ty, self.host.types().composite_slots(ty)?))
            } else {
                None
            }
        } else {
            None
        };
        let Datum::Row(_, fields) = row else {
            return Err(sql_error::invalid_row());
        };
        let width = named.as_ref().map_or(slots.len(), |(_, _, layout)| {
            layout.iter().flatten().count()
        });
        if present && fields.len() != width {
            if let Some(severity) = self.extra_check("strict_multi_assignment") {
                super::extra::report(self.host, super::extra::assignment(severity), severity)?;
            }
        }
        if let Some((slot, _, _)) = named {
            return self.assign(slot, Datum::Row(Oid::RECORD, fields));
        }
        let mut values = fields.into_iter().map(|field| field.value);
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

    fn statement(&mut self, stmt: &Statement) -> error::Result<Flow> {
        let scope = stmt.scope;
        match &stmt.action {
            Action::Transaction { commit, chain } => self.host.end_transaction(*commit, *chain)?,
            Action::Null => (),
            Action::Assign {
                slot,
                path,
                value: expr,
            } => {
                let (value, prefix) = match path {
                    Some(key) => (self.assign_part(*slot, key, expr, scope)?, None),
                    None => {
                        let result = self.evaluate_typed(expr, scope)?;
                        if expr.variable.is_none() {
                            if let (Datum::Named(old, _, prior), Datum::Named(new, _, layout)) =
                                (&self.frame.slots[*slot], &result.value)
                            {
                                if old == new
                                    && sql_spi::RecordLayouts::check(prior, layout).is_err()
                                {
                                    return Err(sql_error::outdated_tuple_descriptor());
                                }
                            }
                        }
                        let prefix = expr.assignment.as_deref().filter(|_| !result.parameterized);
                        (result.value, prefix)
                    }
                };
                self.assign(*slot, value).map_err(|error| {
                    let Some(lhs) = prefix else { return error };
                    annotate(self.host, error, |report| {
                        if report.state == SqlState::STRING_DATA_RIGHT_TRUNCATION {
                            let body = String::from_utf8_lossy(&expr.sql[b"SELECT ".len()..]);
                            add_context(report, format!(r#"PL/pgSQL assignment "{lhs}{body}""#));
                        }
                    })
                })?;
            }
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
                return Ok(Flow::Return(result));
            }
            Action::ReturnNext(value) => self.return_next(value.as_ref(), scope)?,
            Action::ReturnQuery(query) => self.return_query(query, scope)?,
            Action::Cursor(_)
            | Action::Block(_)
            | Action::If { .. }
            | Action::Case { .. }
            | Action::Loop(_)
            | Action::Rethrow
            | Action::Jump { .. } => {
                unreachable!()
            }
        }
        Ok(Flow::Next)
    }
}
