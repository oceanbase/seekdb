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

//! Functions and anonymous blocks share the enclosing statement transaction.
mod compile;
mod diagnostics;
mod exec;
mod extra;
mod portal;
pub(in crate::session) use portal::Portals;
mod raise;
mod read;
mod trigger;
use read::Destination;

use super::{Ddl, Notices, Session};
use crate::session::{compile_read, functions, parse, Access, Parameters};
use catalog::{Oid, Resolver};
use compile::Scope;
pub(super) use compile::{Program, ReturnSpec};
use exec::{Execution, Frame};
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::routines::Volatility, SqlType};
use values::{record, ScalarValue};

pub(super) fn stack_bounds() -> parser::StackBounds {
    parser::StackBounds::with_remaining(stacker::remaining_stack().unwrap_or(1024 * 1024))
}

pub(super) fn locate_body(error: error::Error, source: &[u8], span: parser::Span) -> error::Error {
    match error.downcast::<sql_error::LocatedDiagnostic>() {
        Ok(located) => {
            let padding = span.end.saturating_sub(span.start + source.len());
            if padding > 0 && padding.is_multiple_of(2) {
                located
                    .diagnostic
                    .at_offset(span.start + padding / 2 + located.offset)
                    .into()
            } else {
                let mut report = located.diagnostic;
                let position = String::from_utf8_lossy(&source[..located.offset])
                    .chars()
                    .count()
                    + 1;
                report.internal_query =
                    Some((String::from_utf8_lossy(source).into_owned(), position));
                report.into()
            }
        }
        Err(error) => error,
    }
}

#[derive(Clone)]
enum Datum {
    Null,
    Scalar(Oid, ScalarValue),
    Named(Oid, Vec<Datum>),
    Row(Oid, Vec<Field>),
}

#[derive(Clone)]
struct Field {
    name: String,
    ty: SqlType,
    value: Datum,
}

impl Datum {
    fn query_row(
        resolver: Resolver<'_, '_>,
        columns: &[crate::SelectColumn],
        values: Option<Vec<ScalarValue>>,
    ) -> error::Result<Self> {
        let mut values = values.into_iter().flatten();
        let mut fields = Vec::with_capacity(columns.len());
        for column in columns {
            let ty = column.descriptor.sql_type.clone();
            let value = values.next().unwrap_or(ScalarValue::NULL);
            fields.push(Field {
                name: std::str::from_utf8(&column.name)?.into(),
                value: Self::read(resolver, ty.clone(), value)?,
                ty,
            });
        }
        Ok(Self::Row(Oid::RECORD, fields))
    }

    fn read(resolver: Resolver<'_, '_>, ty: SqlType, value: ScalarValue) -> error::Result<Self> {
        if value.is_null() {
            return Ok(Self::Null);
        }
        if let Some(ty) = ty.base_type().builtin() {
            return Ok(Self::Scalar(ty, value));
        }
        if ty.record_element().is_some() || ty.range_subtype().is_some() {
            return Ok(Self::Scalar(ty.oid(), value));
        }
        let text = scalar::postgres_text(&value, Oid::TEXT)?;
        Self::decode(resolver, ty, text, 0)
    }

    fn decode(
        resolver: Resolver<'_, '_>,
        ty: SqlType,
        text: String,
        depth: usize,
    ) -> error::Result<Self> {
        if let Some(ty) = ty.builtin() {
            return Ok(Self::Scalar(ty, scalar::postgres_input(text, ty, -1)?));
        }
        if depth >= 64 {
            return Err(sql_error::unsupported());
        }
        let layout = resolver.composite_slots(ty.oid())?;
        let values = if layout.iter().all(Option::is_none) && text == "()" {
            Vec::new()
        } else {
            record::parse(text.as_bytes()).map_err(|_| sql_error::invalid_row())?
        };
        let mut values = values.into_iter();
        let mut fields = Vec::with_capacity(layout.len());
        for slot in layout {
            fields.push(match slot {
                None => Self::Null,
                Some((_, field)) => match values.next().ok_or_else(sql_error::invalid_row)? {
                    None => Self::Null,
                    Some(bytes) => Self::decode(
                        resolver,
                        field,
                        std::str::from_utf8(&bytes)?.into(),
                        depth + 1,
                    )?,
                },
            });
        }
        if values.next().is_some() {
            return Err(sql_error::invalid_row());
        }
        Ok(Self::Named(ty.oid(), fields))
    }

    fn fields(&self, resolver: Resolver<'_, '_>) -> error::Result<Vec<(String, SqlType, &Self)>> {
        match self {
            Self::Row(_, fields) => Ok(fields
                .iter()
                .map(|f| (f.name.clone(), f.ty.clone(), &f.value))
                .collect()),
            Self::Named(oid, fields) => Ok(resolver
                .composite_slots(*oid)?
                .into_iter()
                .enumerate()
                .filter_map(|(i, slot)| {
                    slot.map(|(name, ty)| (name, ty, fields.get(i).unwrap_or(&Self::Null)))
                })
                .collect()),
            _ => Err(sql_error::unsupported()),
        }
    }

    fn display(&self, resolver: Resolver<'_, '_>) -> error::Result<String> {
        match self {
            Self::Null => Ok("<NULL>".into()),
            Self::Scalar(Oid::BOOL, value) => Ok(scalar::diagnostic_value(value, Oid::BOOL)?),
            Self::Scalar(ty, value) if ty.as_builtin().is_none() => {
                Ok(scalar::postgres_text(value, Oid::TEXT)?)
            }
            Self::Scalar(ty, value) => Ok(scalar::postgres_text(value, *ty)?),
            _ => {
                let mut out = vec![b'('];
                for (i, (_, _, value)) in self.fields(resolver)?.into_iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    if !matches!(value, Self::Null) {
                        record::append(&mut out, value.display(resolver)?.as_bytes());
                    }
                }
                out.push(b')');
                Ok(std::str::from_utf8(&out)?.into())
            }
        }
    }
}

impl Datum {
    fn into_domain(
        self,
        session: &Session,
        access: &Access<'_>,
        domain: &SqlType,
    ) -> error::Result<Self> {
        let base = domain.base_type();
        let value = self.assignment(session, access, base.oid())?;
        let scalar = value.scalar()?;
        for check in access.resolver()?.domain_input_checks(domain.oid())? {
            check.verify("", std::slice::from_ref(&scalar), None)?;
        }
        Ok(value)
    }

    fn assignment(
        self,
        session: &Session,
        access: &Access<'_>,
        target: Oid,
    ) -> error::Result<Self> {
        let Self::Scalar(source, ref value) = self else {
            return self.cast(target);
        };
        if source == target
            || !source.is_builtin()
            || !target.as_builtin().is_some_and(|ty| !ty.pseudo())
        {
            return self.cast(target);
        }
        let resolver = access.resolver()?;
        let catalog =
            crate::catalog::Snapshot::new((), crate::catalog::Parameters::Simple, resolver);
        if !binding::can_assign(&catalog, source, target)? {
            if source == Oid::BOOL {
                let text = scalar::diagnostic_value(value, source)?;
                return Ok(Self::Scalar(
                    target,
                    scalar::postgres_input(text, target, -1)?,
                ));
            }
            return self.cast(target);
        }
        let input = query::Expr::Parameter(query::BoundParameter::Value {
            index: 0,
            parameter_type: source.sql_type(),
        });
        let assigned = binding::assignment_expression(&catalog, input, target.sql_type())?;
        let program = codegen::row_assignment(&assigned, &[], target.sql_type())?;
        let functions = functions::Calls::new(session, access);
        let result = functions.evaluate(|ctx| {
            Ok(program.evaluate_with_values(&[], std::slice::from_ref(value), ctx)?)
        }).map_err(|error| {
            let function = resolver.cast(source, target).ok().flatten().and_then(|cast| cast.sql_function());
            let Some(name) = function.and_then(|oid| resolver.function_label(oid).ok()) else {
                return error;
            };
            exec::annotate(error, |report| {
                exec::add_context(report, format!(r#"SQL function "{name}" statement 1"#));
            })
        })?;
        if functions.changes().is_some() {
            return Err(sql_error::unsupported());
        }
        Self::read(resolver, target.sql_type(), result)
    }

    fn cast(self, target: Oid) -> error::Result<Self> {
        match self {
            Self::Null => Ok(Self::Null),
            Self::Row(oid, _) | Self::Named(oid, _) if target == oid || target == Oid::RECORD => {
                Ok(self)
            }
            Self::Scalar(oid, _) if target == oid => Ok(self),
            Self::Scalar(oid, value) if target.as_builtin().is_some_and(|ty| !ty.pseudo()) => {
                let text = scalar::postgres_text(&value, oid)?;
                if target == Oid::BOOL {
                    let boolean = sql_types::postgres::parse_boolean(&text).ok_or_else(|| {
                        Diagnostic::error(
                            SqlState::INVALID_TEXT_REPRESENTATION,
                            format!(r#"invalid input syntax for type boolean: "{text}""#),
                        )
                    })?;
                    return Ok(Self::Scalar(target, ScalarValue::boolean(boolean)));
                }
                Ok(Self::Scalar(
                    target,
                    scalar::postgres_input(text, target, -1)?,
                ))
            }
            _ => Err(Diagnostic::error(
                SqlState::DATATYPE_MISMATCH,
                "record assignment has incompatible type",
            )
            .into()),
        }
    }

    fn return_value(self, resolver: Resolver<'_, '_>, target: Oid) -> error::Result<ScalarValue> {
        if !matches!(self, Self::Row(..) | Self::Named(..)) {
            return self.cast(target)?.scalar();
        }
        if target != Oid::RECORD && target.as_builtin().is_some() {
            let text = self.display(resolver)?;
            return Ok(scalar::postgres_input(text, target, -1)?);
        }
        if let Self::Row(_, fields) = &self {
            if target != Oid::RECORD {
                let layout = resolver.composite_fields(target)?;
                let mut mismatch = Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "returned record type does not match expected record type",
                );
                for (i, (field, (name, ty))) in fields.iter().zip(&layout).enumerate() {
                    if field.ty.oid() != ty.oid() {
                        mismatch.detail = Some(format!(
                            r#"Returned type {} does not match expected type {} in column "{name}" (position {})."#,
                            resolver.format_type(field.ty.oid(), None)?,
                            resolver.format_type(ty.oid(), None)?,
                            i + 1
                        ));
                        return Err(mismatch.into());
                    }
                }
                if fields.len() != layout.len() {
                    mismatch.detail = Some(format!("Number of returned columns ({}) does not match expected column count ({}).",fields.len(),layout.len()));
                    return Err(mismatch.into());
                }
            }
        }
        Ok(ScalarValue::binary(
            self.display(resolver)?.into_bytes().into(),
        ))
    }

    fn scalar(&self) -> error::Result<ScalarValue> {
        match self {
            Self::Null => Ok(ScalarValue::NULL),
            Self::Scalar(_, value) => Ok(value.clone()),
            _ => Err(sql_error::unsupported()),
        }
    }
}


enum Bindings<'a, 'p> {
    Locals(&'a Frame<'p>, Scope),
    Using(Vec<(SqlType, ScalarValue)>),
}

struct QueryResult {
    row: Datum,
    processed: u64,
    parameterized: bool,
}

enum ReadPurpose<'a> {
    Cursor(Option<&'a mut Option<catalog::RelationVersion>>),
    Query(Option<&'a mut Vec<(usize, String)>>),
    Expression(&'a mut bool),
}

impl Session {
    fn bind_block_sql<'a>(
        &self,
        access: &Access<'_>,
        source: &'a [u8],
        locals: Bindings<'_, '_>,
    ) -> error::Result<(
        crate::ParsedStatement<'a>,
        Vec<Option<SqlType>>,
        Vec<ScalarValue>,
    )> {
        self.bind_parameters(access, source, locals, None)
    }

    fn bind_parameters<'a>(
        &self,
        access: &Access<'_>,
        source: &'a [u8],
        locals: Bindings<'_, '_>,
        mut names: Option<&mut Vec<(usize, String)>>,
    ) -> error::Result<(
        crate::ParsedStatement<'a>,
        Vec<Option<SqlType>>,
        Vec<ScalarValue>,
    )> {
        let settings = access.settings.map(|(_, settings)| settings).unwrap_or(&self.settings);
        let mut parsed = parse(source, Self::compile_settings_for(settings))?;
        let mut parameters = Vec::new();
        let mut types = Vec::new();
        match locals {
            Bindings::Locals(frame, scope) => {
                let ns = &frame.program.namespace;
                let mode = frame.program.variable_conflict.unwrap_or_else(|| {
                    use parser::VariableConflict;
                    match settings.get(variables::Key::PlpgsqlVariableConflict) {
                        Some(variables::Value::Text(s)) if s == "use_variable" => {
                            VariableConflict::UseVariable
                        }
                        Some(variables::Value::Text(s)) if s == "use_column" => {
                            VariableConflict::UseColumn
                        }
                        _ => VariableConflict::Error,
                    }
                });
                for (slot, field) in parsed.bind_locals(mode, |label, name, field| {
                    if let Some(field) = field {
                        let slot = ns.lookup(scope, label, name)?;
                        return Some((slot, Some(frame.field_index(slot, field)?)));
                    }
                    if let Some(slot) = ns.lookup(scope, label, name) {
                        if frame.program.result.oid() == Oid::TRIGGER
                            && slot < frame.program.inputs
                            && ns.layouts.contains_key(&ns.types[slot])
                        {
                            return Some((slot, None));
                        }
                        return (ns.types[slot].as_builtin().is_some_and(|ty| !ty.pseudo())
                            || ns.declared.get(&slot).is_some_and(|ty| ty.range_subtype().is_some()))
                            .then_some((slot, None));
                    }
                    let slot = ns.lookup(scope, None, label?)?;
                    Some((slot, Some(frame.field_index(slot, name)?)))
                })? {
                    let value = &frame.slots[slot];
                    let (ty, value, field_name) = match field {
                        Some(index) => {
                            let (name, ty, value) = frame.field(slot, index)?;
                            (ty.clone(), value, Some(name))
                        }
                        None if ns.layouts.contains_key(&ns.types[slot]) => {
                            let ty = SqlType::composite(ns.types[slot]).ok_or_else(sql_error::invalid_row)?;
                            (ty, value, None)
                        }
                        None => (
                            ns.declared
                                .get(&slot)
                                .cloned()
                                .unwrap_or_else(|| ns.types[slot].sql_type()),
                            value,
                            None,
                        ),
                    };
                    if let Some(names) = &mut names {
                        let (order, name) = ns.parameter_ref(slot).ok_or_else(sql_error::invalid_row)?;
                        let name = match field_name {
                            Some(field) => format!("{name}.{field}"),
                            None => name.to_owned(),
                        };
                        names.push((order, name));
                    }
                    types.push(Some(ty));
                    parameters.push(match value {
                        Datum::Row(_, _) | Datum::Named(_, _) if field.is_none() => {
                            frame.composite_parameter(slot)?
                        }
                        _ => value.scalar()?,
                    });
                }
            }
            Bindings::Using(args) => {
                for (ty, value) in args {
                    if let Some(names) = &mut names {
                        let pos = parameters.len() + 1;
                        names.push((pos, format!("${pos}")));
                    }
                    types.push(Some(ty));
                    parameters.push(value);
                }
                parsed.check_block_parameters(types.len())?;
            }
        }
        Ok((parsed, types, parameters))
    }

    fn prepare_block_read(
        &self,
        access: &Access<'_>,
        source: &[u8],
        locals: Bindings<'_, '_>,
        purpose: ReadPurpose<'_>,
    ) -> error::Result<
        Option<(
            crate::session::ReadPlan,
            Vec<Option<SqlType>>,
            Vec<ScalarValue>,
        )>,
    > {
        let (cursor, names, constant) = match purpose {
            ReadPurpose::Query(names) => (None, names, None),
            ReadPurpose::Cursor(locator) => (Some(locator), None, None),
            ReadPurpose::Expression(constant) => (None, None, Some(constant)),
        };
        let (parsed, types, parameters) = self.bind_parameters(access, source, locals, names)?;
        let mode = if types.is_empty() {
            Parameters::Simple
        } else {
            Parameters::Prepared(&types)
        };
        let query = match parsed.classify()? {
            crate::Statement::Select {
                query,
                explain: None,
            } => query,
            crate::Statement::Select {
                query,
                explain: Some(parser::query::ExplainFormat::CostsOff { verbose }),
            } => {
                let (columns, rows) = crate::session::explain::describe(access, query, mode, verbose)
                    .map_err(|err| parsed.locate(err))?;
                let plan = crate::session::ReadPlan::materialized(columns, rows)?;
                return Ok(Some((plan, types, parameters)));
            }
            crate::Statement::Write(write) if cursor.is_some() => {
                exec::query::validate_cursor_write(access, write, mode, &parsed)?;
                return Ok(None);
            }
            _ => return Ok(None),
        };
        crate::session::check_parallel_read(access, query)?;
        let resolver = access.resolver()?;
        let mut analyzed = crate::select::analyze_select(
            resolver, b"", query, crate::select::SelectPurpose::Execute(mode), || Ok(access),
        ).map_err(|err| parsed.locate(err))?;
        if let Some(Some(locator)) = cursor {
            *locator = analyzed.cursor_locator()?;
        }
        if let Some(constant) = constant {
            // Only a constant can fail during PG's planning-time expression evaluation.
            *constant = parameters.is_empty() && analyzed.query.relations.is_empty()
                && analyzed.query.subqueries.is_empty()
                && analyzed.query.projection.iter().all(|target|
                    !target.expression.exceeds_volatility(Volatility::Immutable));
        }
        let plan = analyzed.plan(resolver).map_err(|err| parsed.locate(err))?;
        Ok(Some((plan, types, parameters)))
    }

    fn block_query(
        &self,
        access: &Access<'_>,
        source: &[u8],
        destination: Destination<'_>,
        locals: Bindings<'_, '_>,
        pending: Option<&mut crate::rows::DeferredChecks>,
        run: exec::Run<'_>,
    ) -> error::Result<QueryResult> {
        let mut names = Vec::new();
        let print = matches!(
            destination,
            Destination::Into {
                strict: true,
                print: true,
                ..
            }
        );
        let sql_error_context = |err| match destination {
            Destination::Expression(_) | Destination::Row(_) | Destination::Subscript => err,
            Destination::Perform | Destination::Into { .. } => exec::sql_context(err, source, 0),
        };
        let mut constant = false;
        let purpose = match destination {
            Destination::Expression(_) => ReadPurpose::Expression(&mut constant),
            _ => ReadPurpose::Query(print.then_some(&mut names)),
        };
        let (plan, types, parameters) = self
            .prepare_block_read(access, source, locals, purpose)
            .map_err(sql_error_context)?
            .ok_or_else(sql_error::unsupported)?;
        if matches!(destination, Destination::Subscript) {
            if let [column] = plan.columns() {
                read::check_subscript(access.resolver()?, column.descriptor.sql_type.oid())?;
            }
        }
        let rows = read::execute(self, access, &plan, &parameters, destination, pending, run)
            .map_err(|err| {
                let Destination::Expression(prefix) = destination else {
                    return sql_error_context(err);
                };
                if !constant {
                    return err;
                }
                exec::annotate(err, |report| {
                    if report.context.is_none() && report.position.is_none() {
                        let body = String::from_utf8_lossy(&source[b"SELECT ".len()..]);
                        report.context = Some(match prefix {
                            Some(lhs) => format!(r#"PL/pgSQL assignment "{lhs}{body}""#),
                            None => format!(r#"PL/pgSQL expression "{body}""#),
                        });
                    }
                })
            })?;
        read::check_cardinality(destination, rows.processed)
            .map_err(|err| diagnostics::strict_detail(err, &names, &types, &parameters))?;
        let mut row = if matches!(destination, Destination::Perform) {
            Datum::Null
        } else {
            Datum::query_row(access.resolver()?, plan.columns(), rows.first)?
        };
        if let (Destination::Row(flags), Datum::Row(_, fields)) = (destination, &mut row) {
            if flags.len() != fields.len() {
                return Err(sql_error::invalid_row());
            }
            for (i, (field, unknown)) in fields.iter_mut().zip(flags).enumerate() {
                field.name = format!("f{}", i + 1);
                if *unknown {
                    field.ty = Oid::UNKNOWN.sql_type();
                }
            }
        }
        Ok(QueryResult {
            row,
            processed: rows.processed,
            parameterized: !parameters.is_empty(),
        })
    }

    fn sql_source_plan(
        &self, access: &Access<'_>, source: &[u8], args: &[SqlType], result: Oid,
    ) -> error::Result<crate::session::ReadPlan> {
        let current = access.settings.map(|(_, s)| s).unwrap_or(&self.settings);
        let parsed = parse(source, Self::compile_settings_for(current))?;
        parsed.check_block_parameters(args.len())?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let types = args.iter().cloned().map(Some).collect::<Vec<_>>();
        let plan = compile_read(access, query, Parameters::Prepared(&types)).map_err(|error| {
            match error.downcast::<sql_error::LocatedDiagnostic>() {
                Ok(located) => {
                    let leading = source.len() - source.trim_ascii_start().len();
                    located.diagnostic.at_offset(leading + located.offset).into()
                }
                Err(error) => error,
            }
        })?;
        let [column] = plan.columns() else { return Err(sql_error::unsupported()) };
        if column.descriptor.sql_type.oid() != result {
            return Err(sql_error::unsupported());
        }
        Ok(plan)
    }

    pub(super) fn validate_sql_source(
        &self, ddl: &Ddl<'_>, source: &[u8], args: &[SqlType], result: Oid,
    ) -> error::Result<()> {
        let env = self.environment(ddl.storage().transaction(), &Default::default());
        self.sql_source_plan(&env.access()?, source, args, result)?;
        Ok(())
    }

    pub(in crate::session) fn call_sql_source(
        &self, access: &Access<'_>, oid: Oid, args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>, settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        Self::with_routine_depth(&self.sql_source_depth, || {
            let block = access.resolver()?.block_function(oid)?;
            let commands = parser::routine_commands(block.source.as_bytes(), stack_bounds());
            if block.definer || block.errors_only || block.definition.result.oid() == Oid::VOID
                || commands.as_ref().is_some_and(|commands| commands.len() > 1)
            {
                let commands = commands.ok_or_else(sql_error::syntax)?;
                return self.run_sql_body(access, &block, args, &commands, pending);
            }
            let catalog::BlockFunction { name, source, definition: def, .. } = block;
            let plan = self.sql_source_plan(access, source.as_bytes(), &def.args, def.result.oid())
                .map_err(|error| {
                    let error = locate_body(error, source.as_bytes(), parser::Span::default());
                    exec::annotate(error, |report| {
                        exec::add_context(report, format!(r#"SQL function "{name}" during startup"#));
                    })
                })?;
            let probe = self.cancellation_probe();
            let run = exec::Run { control: self.read_control(&probe), settings };
            let destination = Destination::Into { strict: false, print: false, fetch: read::Fetch::First };
            let rows = read::execute(self, access, &plan, args, destination, pending, run)
                .map_err(|error| exec::annotate(error, |report| {
                    exec::add_context(report, format!(r#"SQL function "{name}" statement 1"#));
                }))?;
            Ok(rows.first.and_then(|mut row| row.pop()).unwrap_or(ScalarValue::NULL))
        })
    }

    fn with_block_depth<T>(&self, run: impl FnOnce() -> error::Result<T>) -> error::Result<T> {
        Self::with_routine_depth(&self.block_depth, run)
    }

    fn with_routine_depth<T>(
        counter: &std::cell::Cell<usize>, run: impl FnOnce() -> error::Result<T>,
    ) -> error::Result<T> {
        let depth = counter.get();
        if depth >= 16 {
            return Err(Diagnostic::error(
                SqlState::STATEMENT_TOO_COMPLEX,
                "stack depth limit exceeded",
            )
            .into());
        }
        struct Depth<'a>(&'a std::cell::Cell<usize>, usize);
        impl Drop for Depth<'_> {
            fn drop(&mut self) {
                self.0.set(self.1);
            }
        }
        let _restore = Depth(counter, depth);
        counter.set(depth + 1);
        stacker::maybe_grow(1024 * 1024, 2 * 1024 * 1024, run)
    }

    pub(in crate::session) fn call_block(
        &self,
        access: &Access<'_>,
        oid: Oid,
        polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>,
        settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        self.invoke_block(access, oid, polymorphic, args, pending, None, settings)
    }

    fn invoke_block(
        &self,
        access: &Access<'_>,
        oid: Oid,
        polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>,
        mut set: Option<(sql_function::SetContext<'_>, &mut Vec<Vec<ScalarValue>>)>,
        settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        self.with_block_depth(|| {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let current = settings.snapshot();
            let caller = access.settings.map_or(&self.settings, |(_, state)| state);
            let path = self.path_for(current.as_deref().unwrap_or(caller));
            let resolver = access.resolver()?.with_search_path(path);
            let block = resolver.block_function(oid)?;
            let local;
            let settings = if block.definer || block.errors_only || (current.is_none() && caller.current_role() != self.settings.current_role()) {
                local = functions::AttemptSettings::default();
                local.restore(Some(self.invocation_settings(access, &block)?.into()));
                &local
            } else {
                settings
            };
            let current = settings.snapshot();
            let resolver = resolver.with_search_path(self.path_for(current.as_deref().unwrap_or(&self.settings)));
            let catalog::BlockFunction { name, source, names, definition: mut def, role, .. } = block;
            let signature = resolver.object_name(Oid::REGPROCEDURE, oid)?;
            if polymorphic != Default::default() {
                std::sync::Arc::make_mut(&mut def)
                    .specialize(polymorphic, |oid| resolver.function_type(oid))?;
            }
            let types = &def.args;
            let (outputs, bindings) = match &def.body {
                query::FunctionBody::Block { outputs, bindings, .. } if !def.result.is_composite() =>
                    (outputs.as_slice(), bindings.as_slice()),
                _ => (&[][..], &[][..]),
            };
            let program = Program::compile_function(
                resolver,
                source.as_bytes(),
                &name,
                &names,
                types,
                ReturnSpec { ty:def.result.base_type().oid(), returns_set:def.returns_set, outputs, bindings },
            )?;
            let mut frame = Frame::new(&program, resolver, types, args)?;
            frame.routine_oid = oid;
            if def.returns_set {
                let (context, rows) = set.as_mut().ok_or_else(sql_error::unsupported)?;
                frame.set = Some(exec::SetResult::new(context, rows, resolver, &def.result, outputs)?);
            }
            let notice = |message| self.function_notice(message);
            let ddl = self.ddl_context(owner)?.as_role(role).with_notice(&notice);
            let mut notices = Notices::default();
            let result = Execution {
                session: self,
                ddl: &ddl,
                settings,
                notices: &mut notices,
                pending,
                frame,
                signature: &signature,
                read_only: def.volatility != Volatility::Volatile,
            }
            .run();
            self.notices.borrow_mut().extend(notices.0);
            match (result?, def.result.oid()) {
                _ if def.returns_set => Ok(ScalarValue::NULL),
                (_, Oid::VOID) => Ok(ScalarValue::binary(Default::default())),
                (Some(value), _) if def.result.is_domain() => value.into_domain(self, access, &def.result)
                    .and_then(|v| v.scalar()).map_err(|error| exec::annotate(error, |report| {
                        report.context = Some(format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                    })),
                (Some(value), ty) if set.is_some() && (ty == Oid::RECORD || def.result.is_composite()) => {
                    let (mut context, rows) = set.ok_or_else(sql_error::invalid_row)?;
                    exec::SetResult::new(&mut context, rows, resolver, &def.result, outputs)?
                        .append_record(resolver, value, "returned record type does not match expected record type")
                        .map_err(|error| exec::annotate(error, |report| {
                            report.context = Some(format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                        }))?;
                    Ok(ScalarValue::NULL)
                }
                (Some(value), ty) if set.is_some() => {
                    let (mut context, rows) = set.ok_or_else(sql_error::invalid_row)?;
                    let scalar = value.assignment(self, access, ty)?.scalar()?;
                    exec::SetResult::new(&mut context, rows, resolver, &def.result, outputs)?.append(vec![scalar])?;
                    Ok(ScalarValue::NULL)
                }
                (Some(value), ty) => match value {
                    Datum::Scalar(..) => value.assignment(self, access, ty).and_then(|v| v.scalar()),
                    other => other.return_value(resolver, ty),
                }.map_err(|error| {
                    exec::annotate(error, |report| {
                        exec::add_context(report, format!("PL/pgSQL function {signature} while casting return value to function's return type"));
                    })
                }),
                (None, _) => {
                    let mut report = Diagnostic::error(
                        SqlState::FUNCTION_EXECUTED_NO_RETURN_STATEMENT,
                        "control reached end of function without RETURN",
                    );
                    report.context = Some(format!("PL/pgSQL function {signature}"));
                    Err(report.into())
                }
            }
        })
    }

    pub(super) fn run_block(
        &self,
        ddl: &Ddl<'_>,
        source: &[u8],
        notices: &mut Notices,
        settings: &functions::AttemptSettings,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let tx = ddl.storage().transaction();
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let current = settings.snapshot();
        let resolver = self.instance.catalog()?.resolver(&snapshot)
            .with_search_path(self.path_for(current.as_deref().unwrap_or(&self.settings)));
        let name = "inline_code_block";
        let program = Program::compile(resolver, source, name, &[], &[], Oid::VOID, false)?;
        let frame = Frame::new(&program, resolver, &[], &[])?;
        Execution {
            session: self,
            ddl,
            settings,
            notices,
            pending: Some(pending),
            frame,
            signature: name,
            read_only: false,
        }
        .run()?;
        Ok(())
    }
}
