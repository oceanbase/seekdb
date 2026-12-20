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

//! PL/pgSQL anonymous blocks share the enclosing statement transaction.
//! SQL is bound on demand because an earlier utility can change the layout.
use super::{Ddl, Notices, Session};
use crate::session::{compile_read, functions, nested::NestedSql, parse, Access, Parameters};
use catalog::{Oid, Resolver};
use parser::{BlockStatement, BlockTarget, LocalName};
use sql_types::SqlType;
use std::{collections::BTreeMap, num::NonZeroUsize};
use values::{record, ScalarValue};

mod trigger;

#[derive(Clone)]
enum Datum {
    Void,
    ReturnedRow { old: bool, changes: BTreeMap<String, ScalarValue> },
    Null,
    Text(String),
    Named(Oid, Vec<Datum>),
    Row(Vec<(String, SqlType, Datum)>),
    // A missing transition row is SQL NULL, but its fields remain addressable.
    AbsentRow(Vec<(String, SqlType, Datum)>),
    // Explicit assignment of SQL NULL discards the record descriptor.
    // Retain the target layout only to bind a later whole-row assignment.
    UnassignedRow(Vec<(String, SqlType, Datum)>),
}

impl Datum {
    fn read(resolver: Resolver<'_, '_>, ty: SqlType, value: ScalarValue) -> error::Result<Self> {
        if value.is_null() {
            return Ok(Self::Null);
        }
        // Keep regtype (including built-ins) numeric until a caller requests
        // its display name. PL can reuse the same datum as a SQL parameter.
        let output = match ty.base_type().builtin() {
            Some(Oid::REGTYPE) => Oid::OID,
            other => other.unwrap_or(Oid::TEXT),
        };
        let text = scalar::type_output(&value, output)?;
        Self::decode(resolver, ty, text, 0)
    }

    fn decode(resolver: Resolver<'_, '_>, ty: SqlType, text: String, depth: usize) -> error::Result<Self> {
        if ty.base_type().builtin().is_some() {
            return Ok(Self::Text(text));
        }
        if depth >= 64 {
            return Err(sql_error::unsupported());
        }
        let layout = match ty.record_fields() {
            Some(fields) => fields.iter().cloned().map(Some).collect(),
            None => resolver.composite_slots(ty.oid())?,
        };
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
        if let Some(layout) = ty.record_fields() {
            return Ok(Self::Row(layout.iter().cloned().zip(fields)
                .map(|((name, ty), value)| (name, ty, value)).collect()));
        }
        Ok(Self::Named(ty.oid(), fields))
    }

    fn fields(&self, resolver: Resolver<'_, '_>) -> error::Result<Vec<(String, Oid, &Self)>> {
        match self {
            Self::Row(fields) | Self::AbsentRow(fields) => Ok(fields.iter().map(|(n, ty, v)| (n.clone(), ty.oid(), v)).collect()),
            Self::Named(oid, fields) => Ok(resolver
                .composite_slots(*oid)?
                .into_iter()
                .enumerate()
                .filter_map(|(i, slot)| {
                    slot.map(|(name, ty)| (name, ty.oid(), fields.get(i).unwrap_or(&Self::Null)))
                })
                .collect()),
            _ => Err(sql_error::unsupported()),
        }
    }

    /// Assignment to a character variable crosses a type boundary. Resolve
    /// object names now, while an assignment to another OID stays numeric.
    fn for_assignment(self, resolver: Resolver<'_, '_>, source: Oid, target: Oid) -> error::Result<Self> {
        if matches!(target, Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::NAME)
            && source != target && matches!(self, Self::Text(_)) {
            Ok(Self::Text(self.format(resolver, Some(source))?))
        } else {
            Ok(self)
        }
    }

    fn display(&self, resolver: Resolver<'_, '_>) -> error::Result<String> {
        self.format(resolver, None)
    }

    /// RAISE uses the output function of the expression's type. Preserve
    /// numeric OIDs in records passed back as input to subsequent SQL.
    fn format(&self, resolver: Resolver<'_, '_>, output: Option<Oid>) -> error::Result<String> {
        let label = |ty, text: &str| -> error::Result<String> {
            let id = text.parse().map_err(|_| sql_error::invalid_row())?;
            Ok(resolver.object_name(ty, Oid(id))?)
        };
        match self {
            Self::Null | Self::AbsentRow(_) | Self::UnassignedRow(_) => Ok("<NULL>".into()),
            Self::Text(s) => match output {
                Some(Oid::INTERVAL) => Ok(crate::interval::format(
                    crate::interval::parse(s)?, resolver.interval_style(),
                )),
                Some(ty @ (Oid::REGCLASS | Oid::REGTYPE | Oid::REGROLE | Oid::REGNAMESPACE
                    | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR)) => label(ty, s),
                Some(Oid::REGCLASS_ARRAY) => {
                    let mut array = sql_types::postgres::Array::parse(s, Oid::REGCLASS_ARRAY)
                        .ok_or_else(sql_error::invalid_row)?;
                    for entry in array.elements.iter_mut().flatten() {
                        *entry = label(Oid::REGCLASS, entry)?;
                    }
                    Ok(array.to_string())
                }
                _ => Ok(s.clone()),
            },
            _ => {
                let mut out = vec![b'('];
                for (i, (_, ty, value)) in self.fields(resolver)?.into_iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    if !matches!(value, Self::Null) {
                        record::append(&mut out, value.format(resolver, output.map(|_| ty))?.as_bytes());
                    }
                }
                out.push(b')');
                Ok(std::str::from_utf8(&out)?.into())
            }
        }
    }
}

struct FunctionSource<'a> {
    caller_snapshot: Option<&'a engine::Snapshot>,
    name: String,
    body: &'a [u8],
}

impl FunctionSource<'_> {
    fn location(&self, offset: usize, operation: &str) -> String {
        let line = 1 + self.body[..offset].iter().filter(|&&b| b == b'\n').count();
        let preposition = if operation == "statement block local variable initialization" { "during" } else { "at" };
        format!("PL/pgSQL function {} line {line} {preposition} {operation}", self.name)
    }
}

enum SqlSite<'a> {
    Statement(usize, &'a [u8]),
    Execute(usize, &'a [u8]),
    Perform(usize, &'a [u8]),
    Assignment(parser::Span, &'a [u8]),
    Coercion(usize),
    Initialization(usize),
    Return(usize, &'a [u8]),
}

struct BlockOutput<'a> {
    fields: &'a [(String, Oid)],
    ty: Oid,
    rows: Vec<Vec<ScalarValue>>,
    retained: usize,
}

impl BlockOutput<'_> {
    fn push(&mut self, value: ScalarValue, control: executor::ExecContext<'_>) -> error::Result<()> {
        let row = vec![value];
        control.account_rows(&mut self.retained, std::slice::from_ref(&row))?;
        self.rows.push(row);
        Ok(())
    }
}

#[derive(Default)]
struct BlockFrame<'a, 'fields> {
    output: Option<&'a mut BlockOutput<'fields>>,
    cursor_names: std::collections::BTreeSet<String>,
    relations: Vec<crate::rows::CommonRows>,
    function: Option<FunctionSource<'a>>,
    // Keep only changed transition fields. Untouched columns retain their
    // exact physical values rather than round-tripping through PL text.
    changes: BTreeMap<String, BTreeMap<String, ScalarValue>>,
    variables: BTreeMap<String, Variable>,
    checks: Option<std::cell::RefCell<crate::rows::DeferredChecks>>,
    row_count: u64,
}

impl BlockFrame<'_, '_> {
    fn sql_error(&self, error: error::Error, site: SqlSite<'_>) -> error::Error {
        let Some(function) = &self.function else { return error };
        // The statement owner still needs typed lock and retry failures.
        if engine::transaction_failure(&error).is_some() { return error; }
        let mut report = match crate::diagnostic::into_diagnostic(error) {
            Ok(report) => report,
            Err(error) => return error.into(),
        };
        let mut prefix = 0;
        let mut skipped = 0;
        let dynamic = matches!(site, SqlSite::Execute(..));
        let (offset, sql, operation, kind) = match site {
            SqlSite::Statement(pos, sql) => (pos, sql, "SQL statement", "SQL statement"),
            SqlSite::Execute(pos, sql) => (pos, sql, "EXECUTE", "SQL statement"),
            SqlSite::Perform(pos, sql) => (pos, sql, "PERFORM", "SQL statement"),
            SqlSite::Return(pos, sql) => {
                skipped = "SELECT ".len();
                (pos, sql, "RETURN", "PL/pgSQL expression")
            }
            SqlSite::Initialization(pos) => (pos, &[][..], "statement block local variable initialization", ""),
            SqlSite::Coercion(pos) => (pos, &[][..], "assignment", ""),
            SqlSite::Assignment(span, query) => {
                // Only the right hand side is parsed as a SELECT. Positions in
                // the server error refer to the entire assignment in the body.
                let sql = &function.body[span.start..span.end];
                if let Some(rhs) = query.strip_prefix(b"SELECT ") {
                    if let Some(left) = sql.strip_suffix(rhs) {
                        prefix = String::from_utf8_lossy(left).chars().count();
                        skipped = "SELECT ".len();
                    }
                }
                (span.start, sql, "assignment", "PL/pgSQL assignment")
            }
        };
        let sql = String::from_utf8_lossy(if dynamic { sql } else { sql.trim_ascii_end() });
        let location = function.location(offset, operation);
        // A position belongs to this command. Preserve any inner location
        // already attached by a nested routine and add only our call site.
        let context = if matches!(site, SqlSite::Initialization(_) | SqlSite::Coercion(_))
            || (matches!(site, SqlSite::Assignment(..)) && report.position.is_none()
                && matches!(report.state, sql_error::SqlState::CHECK_VIOLATION | sql_error::SqlState::NOT_NULL_VIOLATION))
        {
            location
        } else if let Some(position) = report.position.take() {
            let position = prefix + position.saturating_sub(skipped).max(1);
            report.internal_query = Some(Box::new(sql_error::InternalQuery {
                sql: sql.into_owned(), position,
            }));
            location
        } else if matches!(site, SqlSite::Return(..)) && report.state == sql_error::SqlState::CARDINALITY_VIOLATION {
            format!("query: {sql}\n{location}")
        } else {
            format!("{kind} \"{sql}\"\n{location}")
        };
        report.context = Some(match report.context {
            Some(inner) => format!("{inner}\n{context}"),
            None => context,
        });
        report.into()
    }

    fn set_found(&mut self, found: bool) {
        self.variables.insert("found".into(), Variable {
            modifier: -1,
            tableoid: None, ty: Oid::BOOL, value: Datum::Text(if found { "t" } else { "f" }.into()),
        });
    }
}

/// Keep one descriptor for the entire query, even if it returned no rows.
/// A RECORD remains addressable with NULL fields after an empty FOR.
struct BlockRows {
    columns: Vec<(String, SqlType)>,
    rows: std::vec::IntoIter<Vec<ScalarValue>>,
}

impl BlockRows {
    fn from_query((output, rows): crate::session::QueryRows) -> error::Result<Self> {
        let columns = output.into_iter().map(|column| {
            Ok((String::from_utf8(column.name).map_err(|_| sql_error::invalid_row())?, column.descriptor.sql_type))
        }).collect::<error::Result<Vec<_>>>()?;
        Ok(Self { columns, rows: rows.into_iter() })
    }

    fn record(&self, resolver: Resolver<'_, '_>, values: Option<Vec<ScalarValue>>) -> error::Result<Datum> {
        if values.as_ref().is_some_and(|row| row.len() != self.columns.len()) {
            return Err(sql_error::invalid_row());
        }
        let mut values = values.unwrap_or_default().into_iter();
        let mut fields = Vec::with_capacity(self.columns.len());
        for (name, ty) in &self.columns {
            let value = values.next().unwrap_or(ScalarValue::NULL);
            fields.push((name.clone(), ty.clone(), Datum::read(resolver, ty.clone(), value)?));
        }
        Ok(Datum::Row(fields))
    }
}

fn exception_state(name: &str) -> error::Result<sql_error::SqlState> {
    sql_error::SqlState::from_condition(name).ok_or_else(|| sql_error::Diagnostic::error(
        sql_error::SqlState::UNDEFINED_OBJECT, format!("unrecognized exception condition \"{name}\"")).into())
}

/// The catalog retains the polymorphic declaration. Specialize only this
/// invocation, even when multiple calls share a cached function definition.
fn specialize_parameters(
    def: &mut std::sync::Arc<query::SqlFunction>, polymorphic: Option<Oid>,
) -> error::Result<()> {
    let Some(actual) = polymorphic else { return Ok(()) };
    let element = if def.args.iter().any(|ty| matches!(ty.oid(), Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY)) {
        actual.array_element().ok_or_else(sql_error::invalid_row)?
    } else {
        actual.as_builtin().ok_or_else(sql_error::unsupported)?
    };
    let def = std::sync::Arc::make_mut(def);
    for ty in def.args.iter_mut().chain(std::iter::once(&mut def.result)) {
        match ty.oid() {
            Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY => *ty = actual.sql_type(),
            Oid::ANYELEMENT | Oid::ANYCOMPATIBLE => *ty = element.sql_type(),
            _ => {}
        }
    }
    Ok(())
}

struct Variable {
    modifier: i32,
    tableoid: Option<Oid>,
    ty: Oid,
    value: Datum,
}

impl Datum {
    fn bind(&self, resolver: Resolver<'_, '_>, oid: Oid) -> error::Result<(SqlType, ScalarValue)> {
        let ty = match oid.as_builtin() {
            Some(id) => id.sql_type(),
            None => resolver.domain_type(oid)?.ok_or_else(sql_error::unsupported)?,
        };
        let base = ty.base_type();
        let value = match self {
            Datum::Null => ScalarValue::NULL,
            Datum::Text(text) => scalar::postgres_input(text.clone(), base.builtin().ok_or_else(sql_error::unsupported)?, base.typmod())?,
            _ => return Err(sql_error::unsupported()),
        };
        Ok((ty, value))
    }
}

impl Variable {
    fn accepts_row(&self) -> bool {
        self.tableoid.is_some() || self.ty == Oid::RECORD || matches!(self.value, Datum::Row(_) | Datum::Named(..))
    }

    // Preserve the physical slots of a named record until a write needs a
    // mutable field list. ALTER TABLE can change the visible layout meanwhile.
    fn prepare_fields(&mut self, resolver: Resolver<'_, '_>) -> error::Result<()> {
        if let Datum::Named(oid, values) = &mut self.value {
            let slots = resolver.composite_slots(*oid)?;
            self.value = Datum::Row(slots.into_iter().enumerate().filter_map(|(i, field)| {
                let (name, ty) = field?;
                let value = values.get_mut(i).map(|v| std::mem::replace(v, Datum::Null)).unwrap_or(Datum::Null);
                Some((name, ty, value))
            }).collect());
        }
        Ok(())
    }

    fn assign(&mut self, resolver: Resolver<'_, '_>, value: Datum) -> error::Result<()> {
        if matches!(&value, Datum::Named(oid, _) if *oid == self.ty) {
            self.value = value;
            return Ok(());
        }
        // A named row or %ROWTYPE retains the relation's field names and
        // types across INTO assignments. RECORD takes the query's layout.
        if self.ty != Oid::RECORD {
            if let Datum::Row(fields) = &mut self.value {
                let mut input = match value {
                    Datum::Row(row) => row.into_iter().map(|(_, _, value)| value).collect::<Vec<_>>(),
                    Datum::Null => Vec::new(),
                    _ => return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                        "record assignment has incompatible type").into()),
                }.into_iter();
                let mut next = Vec::with_capacity(fields.len());
                for (name, ty, _) in fields.iter() {
                    let value = input.next().unwrap_or(Datum::Null);
                    if !matches!(value, Datum::Null) && !matches!(&value, Datum::Named(id, _) if *id == ty.oid()) {
                        value.bind(resolver, ty.oid())?;
                    }
                    next.push((name.clone(), ty.clone(), value));
                }
                *fields = next;
                return Ok(());
            }
        }
        if !self.ty.is_builtin() && matches!(value, Datum::Text(_) | Datum::Null)
            && resolver.domain_type(self.ty)?.is_some()
        {
            let (declared, scalar) = value.bind(resolver, self.ty)?;
            for check in resolver.domain_input_checks(self.ty)? {
                check.verify("", std::slice::from_ref(&scalar), None)?;
            }
            self.value = Datum::read(resolver, declared, scalar)?;
            return Ok(());
        }
        if let (true, Datum::Text(text)) = (self.modifier != -1, &value) {
            let scalar = scalar::postgres_input(text.clone(), self.ty, self.modifier)?;
            self.value = Datum::read(resolver, self.ty.sql_type(), scalar)?;
            return Ok(());
        }
        let valid = match &value {
            Datum::Void | Datum::AbsentRow(_) | Datum::UnassignedRow(_) | Datum::ReturnedRow { .. } => false,
            Datum::Null => true,
            Datum::Row(_) => self.ty == Oid::RECORD,
            Datum::Named(oid, _) => self.ty == *oid || self.ty == Oid::RECORD,
            Datum::Text(_) => Oid::as_builtin(self.ty).is_some_and(|ty| !ty.pseudo()),
        };
        if !valid {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::DATATYPE_MISMATCH,
                "record assignment has incompatible type",
            )
            .into());
        }
        self.value = value;
        Ok(())
    }
}

fn unassigned_record(name: &str) -> error::Error {
    let mut report = sql_error::Diagnostic::error(sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!(r#"record "{name}" is not assigned yet"#));
    report.detail = Some("The tuple structure of a not-yet-assigned record is indeterminate.".into());
    report.into()
}

impl BlockFrame<'_, '_> {
    fn assign_field(
        &mut self, resolver: Resolver<'_, '_>, name: &str, field: &str, source: Oid, value: Datum,
    ) -> error::Result<()> {
        let variable = self.variables.get_mut(name).ok_or_else(sql_error::syntax)?;
        variable.prepare_fields(resolver)?;
        if let Datum::AbsentRow(fields) = &mut variable.value {
            variable.value = Datum::Row(std::mem::take(fields));
            variable.tableoid = Some(Oid::INVALID);
        }
        if matches!(variable.value, Datum::UnassignedRow(_)) {
            return Err(unassigned_record(name));
        }
        let Datum::Row(fields) = &mut variable.value else {
            return Err(sql_error::unsupported());
        };
        let (_, ty, target) = fields.iter_mut().find(|(n, _, _)| n == field)
            .ok_or_else(|| sql_error::missing_record_field(name, field))?;
        let scalar = match value.for_assignment(resolver, source, ty.oid())? {
            Datum::Null => ScalarValue::NULL,
            Datum::Text(text) => scalar::postgres_input(
                text, ty.builtin().ok_or_else(sql_error::unsupported)?, ty.typmod(),
            )?,
            _ => return Err(sql_error::unsupported()),
        };
        *target = Datum::read(resolver, ty.clone(), scalar.clone())?;
        if matches!(name, "old" | "new") && self.variables.contains_key("tg_op") {
            self.changes.entry(name.to_owned()).or_default().insert(field.to_owned(), scalar);
        }
        Ok(())
    }

    fn assign_variable(
        &mut self, resolver: Resolver<'_, '_>, name: &str, source: Oid, value: Datum,
    ) -> error::Result<()> {
        if matches!(name, "old" | "new") && self.variables.contains_key("tg_op") {
            // Assign by position. A replacement must supersede any earlier
            // field assignment, including when the query returned no rows.
            let variable = self.variables.get_mut(name).ok_or_else(sql_error::syntax)?;
            let (Datum::Row(target) | Datum::AbsentRow(target) | Datum::UnassignedRow(target))
                = &mut variable.value else { return Err(sql_error::invalid_row()) };
            if matches!(value, Datum::Null) {
                self.changes.remove(name);
                variable.value = Datum::UnassignedRow(std::mem::take(target));
                return Ok(());
            }
            let names = target.iter().map(|(n, _, _)| n.clone()).collect::<Vec<_>>();
            variable.value = Datum::Row(std::mem::take(target));
            let fields = value.fields(resolver)?;
            let mut fields = fields.into_iter();
            for field in names {
                let (ty, datum) = fields.next().map_or((Oid::INVALID, Datum::Null), |(_, ty, v)| (ty, v.clone()));
                self.assign_field(resolver, name, &field, ty, datum)?;
            }
            Ok(())
        } else {
            let variable = self.variables.get_mut(name).ok_or_else(sql_error::syntax)?;
            variable.assign(resolver, value.for_assignment(resolver, source, variable.ty)?)
        }
    }

    fn cursor_name(&self, name: &str) -> error::Result<Option<String>> {
        if !self.cursor_names.contains(name) { return Err(sql_error::syntax()); }
        match &self.variables.get(name).ok_or_else(sql_error::syntax)?.value {
            Datum::Text(value) => Ok(Some(value.clone())),
            Datum::Null => Ok(None),
            _ => Err(sql_error::invalid_row()),
        }
    }

    fn open_cursor_name(&self, name: &str) -> error::Result<String> {
        self.cursor_name(name)?.ok_or_else(|| sql_error::Diagnostic::error(
            sql_error::SqlState::NULL_VALUE_NOT_ALLOWED, format!(r#"cursor variable "{name}" is null"#),
        ).into())
    }

    fn assign_into(
        &mut self, resolver: Resolver<'_, '_>, names: &[BlockTarget], value: Datum,
    ) -> error::Result<()> {
        if let [BlockTarget { name, field: None }] = names {
            let target = self.variables.get_mut(name).ok_or_else(sql_error::syntax)?;
            if target.accepts_row() {
                target.prepare_fields(resolver)?;
                return self.assign_variable(resolver, name, Oid::RECORD, value);
            }
        }
        let Datum::Row(fields) = value else { return Err(sql_error::invalid_row()) };
        let mut fields = fields.into_iter();
        // Non-STRICT SELECT INTO pads missing columns with NULL.
        for BlockTarget { name, field } in names {
            let (ty, value) = fields.next().map_or((Oid::INVALID, Datum::Null), |(_, ty, value)| (ty.oid(), value));
            if let Some(field) = field {
                self.assign_field(resolver, name, field, ty, value)?;
            } else {
                self.assign_variable(resolver, name, ty, value)?;
            }
        }
        Ok(())
    }
}

fn block_parameters(
    resolver: Resolver<'_, '_>, names: &[String], types: &[SqlType], args: &[ScalarValue],
) -> error::Result<BTreeMap<String, Variable>> {
    if types.len() != args.len() {
        return Err(sql_error::invalid_row());
    }
    let mut variables = BTreeMap::new();
    for (i, (ty, value)) in types.iter().zip(args).enumerate() {
        // A NULL argument still has the tuple descriptor of its declared
        // row type. Keep fields addressable without constructing a non-null row.
        let value = if value.is_null() && ty.is_composite() && !ty.is_domain() && ty.oid() != Oid::RECORD {
            Datum::AbsentRow(resolver.composite_fields(ty.oid())?.into_iter()
                .map(|(name, ty)| (name, ty, Datum::Null)).collect())
        } else {
            Datum::read(resolver, ty.clone(), value.clone())?
        };
        if let Some(name) = names.get(i).filter(|s| !s.is_empty()) {
            variables.insert(name.clone(), Variable { modifier: -1, tableoid: None, ty: ty.oid(), value: value.clone() });
        }
        variables.insert(format!("${}", i + 1), Variable { modifier: -1, tableoid: None, ty: ty.oid(), value });
    }
    Ok(variables)
}

/// PL parameters are substituted before SQL binding. Check which record
/// fields also resolve to a RETURNING image while both namespaces exist.
fn check_returning_locals(
    parsed: &crate::ParsedStatement<'_>, resolver: Resolver<'_, '_>, names: &[LocalName<'_>],
) -> error::Result<()> {
    if !names.iter().any(|n| matches!(n, LocalName::Field(..))) { return Ok(()); }
    let crate::Statement::Write(write) = parsed.classify()? else { return Ok(()) };
    let Some((_, projection)) = write.node.returning_projection() else { return Ok(()) };
    let query = projection.as_query().ok_or_else(sql_error::invalid_row)?;
    let images = query.sources().iter().filter_map(|s| s.returning_image().map(|(name, _)| name)).collect::<Vec<_>>();
    if images.is_empty() { return Ok(()); }
    let Some(target) = query.sources().first().and_then(|s| s.as_named_table()) else { return Ok(()) };
    let Some(table) = resolver.relation(catalog::TableName {
        schema: target.schema.map(|n| std::str::from_utf8(n.as_text())).transpose()?.unwrap_or_default(),
        table: std::str::from_utf8(target.name.as_text())?,
    })? else { return Ok(()) };
    let fields = resolver.composite_slots(resolver.relation_type_oid(table.oid())?)?;
    for item in query.projections() {
        let conflict = item.expression().as_node().find_column_reference(|path| {
            let [record, field] = path else { return false };
            let (record, field) = (record.as_text(), field.as_text());
            images.contains(&record)
                && names.iter().any(|name| matches!(name, LocalName::Field(r, f)
                    if r.as_bytes() == record && f.as_bytes() == field))
                && fields.iter().flatten().any(|(name, _)| name.as_bytes() == field)
        });
        if let Some(node) = conflict {
            let path = node.column_path().ok_or_else(sql_error::invalid_row)?;
            let reference = format!("{}.{}", std::str::from_utf8(path[0].as_text())?, std::str::from_utf8(path[1].as_text())?);
            let mut report = sql_error::Diagnostic::error(sql_error::SqlState::AMBIGUOUS_COLUMN,
                format!(r#"column reference "{reference}" is ambiguous"#));
            report.detail = Some("It could refer to either a PL/pgSQL variable or a table column.".into());
            return Err(parsed.locate(report.at_offset(node.span().start).into()));
        }
    }
    Ok(())
}

impl Session {
    fn bind_block_sql<'a>(
        &self, resolver: Resolver<'_, '_>, source: &'a [u8], variables: &BTreeMap<String, Variable>,
    ) -> error::Result<(crate::ParsedStatement<'a>, Vec<Option<SqlType>>, Vec<ScalarValue>)> {
        let mut parsed = parse(source, self.compile_settings())?;
        let mut names = Vec::new();
        let mut locals = Vec::new();
        let mut layouts = BTreeMap::new();
        for var in variables.values() {
            if let Datum::Named(oid, _) = &var.value {
                if let std::collections::btree_map::Entry::Vacant(entry) = layouts.entry(*oid) {
                    entry.insert(resolver.composite_slots(*oid)?);
                }
            }
        }
        // The system attribute belongs to the tuple, not its composite type.
        // Keep it out of whole-row values and visible star expansion.
        #[derive(Clone, Copy)]
        enum Local<'a> {
            Datum(Oid, &'a Datum),
            TableOid(Option<Oid>),
            Unassigned(&'a str),
        }
        for (name, var) in variables {
            if let Some(oid) = var.tableoid {
                names.push(LocalName::System(name, "tableoid"));
                locals.push(match var.value {
                    Datum::AbsentRow(_) => Local::TableOid(None),
                    Datum::UnassignedRow(_) => Local::Unassigned(name),
                    _ => Local::TableOid(Some(oid)),
                });
            }
            if let Datum::Named(oid, values) = &var.value {
                names.push(LocalName::Record(name));
                locals.push(Local::Datum(*oid, &var.value));
                for (i, slot) in layouts[oid].iter().enumerate() {
                    if let Some((field, ty)) = slot {
                        names.push(LocalName::Field(name, field));
                        locals.push(Local::Datum(ty.oid(), values.get(i).unwrap_or(&Datum::Null)));
                    }
                }
            } else if let Datum::Row(fields) | Datum::AbsentRow(fields) | Datum::UnassignedRow(fields) = &var.value {
                if var.ty != Oid::RECORD {
                    names.push(LocalName::Record(name));
                    locals.push(Local::Datum(var.ty, &var.value));
                }
                for (field, ty, value) in fields {
                    names.push(LocalName::Field(name, field));
                    locals.push(if matches!(var.value, Datum::UnassignedRow(_)) {
                        Local::Unassigned(name)
                    } else { Local::Datum(ty.oid(), value) });
                }
            } else if var.ty.as_builtin().is_some_and(|ty| !ty.pseudo())
                || (!var.ty.is_builtin() && resolver.domain_type(var.ty)?.is_some())
            {
                names.push(LocalName::Value(name));
                locals.push(Local::Datum(var.ty, &var.value));
            }
        }
        let mut parameters = Vec::new();
        let mut types = Vec::new();
        check_returning_locals(&parsed, resolver, &names)?;
        for index in parsed.bind_locals(&names)? {
            let (oid, value) = match locals[index] {
                Local::Datum(ty, value) => (ty, value),
                Local::Unassigned(name) => return Err(unassigned_record(name)),
                Local::TableOid(oid) => {
                    types.push(Some(sql_types::Oid::OID.sql_type()));
                    parameters.push(oid.map_or(ScalarValue::NULL, |id| ScalarValue::bigint(id.into())));
                    continue;
                }
            };
            let (ty, value) = match value {
                Datum::Named(..) | Datum::Row(_) | Datum::AbsentRow(_) | Datum::UnassignedRow(_) => {
                    let ty = resolver.resolve_type(oid, -1, Oid::INVALID)?;
                    let raw = if matches!(value, Datum::AbsentRow(_) | Datum::UnassignedRow(_)) {
                        ScalarValue::NULL
                    } else {
                        ScalarValue::from_bytes(&ty, value.display(resolver)?.as_bytes()).map_err(|_| sql_error::invalid_row())?
                    };
                    (ty, raw)
                }
                _ => value.bind(resolver, oid)?,
            };
            types.push(Some(ty));
            parameters.push(value);
        }
        Ok((parsed, types, parameters))
    }

    fn read_block_rows(
        &self,
        access: &Access<'_>,
        source: &[u8],
        row_limit: Option<usize>,
        control: executor::ExecContext<'_>,
        frame: &BlockFrame,
    ) -> error::Result<BlockRows> {
        BlockRows::from_query(self.block_select(access, source, row_limit, control, frame)?)
    }

    fn block_select(
        &self, access: &Access<'_>, source: &[u8], row_limit: Option<usize>,
        control: executor::ExecContext<'_>, frame: &BlockFrame,
    ) -> error::Result<crate::session::QueryRows> {
        let (parsed, types, parameters) = self.bind_block_sql(access.resolver()?, source, &frame.variables)?;
        let crate::Statement::Select { query, explain } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let mode = if types.is_empty() { Parameters::Simple } else { Parameters::Prepared(&types) };
        let tx = access.owner.ok_or_else(sql_error::unsupported)?;
        let snapshot = frame.function.as_ref().and_then(|f| f.caller_snapshot);
        if query.node.contains_query_lock() && snapshot.is_some() {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "SELECT FOR UPDATE is not allowed in a non-volatile function").into());
        }
        let nested = NestedSql::new(self, tx, control).with_relations(&frame.relations).with_snapshot(snapshot);
        match explain {
            None => nested.query(query, (mode, &parameters), row_limit, frame.checks.as_ref()),
            Some(parser::query::ExplainFormat::AnalyzeCostsOff) if query.node.as_query().is_some() =>
                nested.analyze(query, (mode, &parameters), frame.checks.as_ref()),
            _ => Err(sql_error::unsupported()),
        }.map_err(|err| parsed.locate(err))
    }

    fn block_query(
        &self,
        access: &Access<'_>,
        source: &[u8],
        frame: &BlockFrame,
        control: executor::ExecContext<'_>,
    ) -> error::Result<Datum> {
        Ok(self.block_scalar(access, source, frame, control)?.1)
    }

    fn block_scalar(
        &self, access: &Access<'_>, source: &[u8], frame: &BlockFrame, control: executor::ExecContext<'_>,
    ) -> error::Result<(Oid, Datum)> {
        // A scalar expression accepts zero or one row. Stop at the second
        // even for an unbounded source. Non-strict INTO still requests one.
        let mut result = self.read_block_rows(access, source, Some(2), control, frame)?;
        if result.rows.len() > 1 {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::CARDINALITY_VIOLATION,
                "query returned more than one row").into());
        }
        let [(_, ty)] = result.columns.as_slice() else { return Err(sql_error::unsupported()) };
        let Some(mut row) = result.rows.next() else { return Ok((ty.oid(), Datum::Null)) };
        if row.len() != 1 { return Err(sql_error::invalid_row()); }
        let value = row.pop().ok_or_else(sql_error::invalid_row)?;
        Ok((ty.oid(), Datum::read(access.resolver()?, ty.clone(), value)?))
    }

    /// Run a user routine after acquiring the RI probe snapshot. Earlier
    /// AFTER triggers and operations inside the routine share the same tx.
    pub(crate) fn reference_function(
        &self, tx: &engine::Transaction, oid: Oid, args: &[ScalarValue], pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<ScalarValue> {
        let access = Access {
            statement: None, path: self.search_path(), prepared: Some(&self.statements), cursors: Some(&self.activity.cursors), commands: Some(&self.commands),
            settings: Some((self.config.as_ref(), self.execution_settings())), statement_settings: None,
            bindings: Default::default(), common: &[], transition_tables: &[], owner: Some(tx), reads: None,
            instance: &self.instance, snapshot: self.instance.engine().catalog_snapshot(tx)?,
        };
        let resolver = access.resolver()?;
        let def = resolver.cast_function(oid)?;
        if let query::FunctionBody::Expression(expr) = &def.body {
            let columns = (1..=args.len() as u64).collect::<Vec<_>>();
            return crate::compile_row_expression(expr, &columns)?.evaluate(args);
        }
        self.call_block(&access, oid, args, None, Some(pending))
    }

    fn sql_utility(
        &self, owner: &engine::Transaction, source: &[u8],
        volatility: sql_types::postgres::routines::Volatility, control: executor::ExecContext<'_>,
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let parsed = parse(source, self.compile_settings())?;
        if let crate::Statement::Write(write) = parsed.classify()? {
            if volatility != sql_types::postgres::routines::Volatility::Volatile {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "UPDATE is not allowed in a non-volatile function").into());
            }
            NestedSql::new(self, owner, control).write(pending.ok_or_else(sql_error::unsupported)?,
                write, (Parameters::Simple, &[]))?;
            return Ok(ScalarValue::NULL);
        }
        let crate::Statement::Ddl(command @ crate::DdlStatement::CreateAs { .. }) = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        if volatility != sql_types::postgres::routines::Volatility::Volatile {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "CREATE TABLE AS is not allowed in a non-volatile function").into());
        }
        let mut notices = Notices::default();
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(owner)?.with_notice(&notice);
        let result = NestedSql::new(self, owner, control).utility(&ddl, command, &mut notices,
            &mut None, pending.ok_or_else(sql_error::unsupported)?);
        self.notices.borrow_mut().extend(notices.0);
        result?;
        // A SQL utility statement has no result tuple, including for VOID.
        Ok(ScalarValue::NULL)
    }

    pub(in crate::session) fn call_block(
        &self,
        access: &Access<'_>,
        oid: Oid,
        args: &[ScalarValue],
        polymorphic: Option<Oid>,
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let owner = access.owner.ok_or_else(sql_error::unsupported)?;
        let depth = self.block_depth.get();
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::STATEMENT_TOO_COMPLEX,
                "stack depth limit exceeded",
            )
            .into());
        }
        let resolver = access.resolver()?;
        let (source, names, mut def) = resolver.block_function(oid)?;
        specialize_parameters(&mut def, polymorphic)?;
        if matches!(def.body, query::FunctionBody::SqlQuery { .. }) {
            let probe = self.cancellation_probe();
            let control = self.nested_control(owner, &probe)?;
            // SQL and PL use the same visibility rule. Only volatile functions
            // see rows already modified by the calling statement.
            let current;
            let access = if def.volatility == sql_types::postgres::routines::Volatility::Volatile
                && def.result.oid() != Oid::VOID {
                current = self.access_for(Some(owner), None)?;
                &current
            } else {
                access
            };
            let utility = def.result.oid() == Oid::VOID && matches!(
                parse(source.as_bytes(), self.compile_settings())?.classify()?, crate::Statement::Ddl(_) | crate::Statement::Write(_));
            self.block_depth.set(depth + 1);
            let result = if utility {
                self.sql_utility(owner, source.as_bytes(), def.volatility, control, pending).map(Some)
            } else {
                self.function_query(access, source.as_bytes(), &names, &def.args, &def.result, Some((args, control)), None)
            };
            self.block_depth.set(depth);
            // A row constructor is non-strict. It cannot be inlined across
            // a STRICT function boundary, so keep the SQL call context.
            if def.strict && def.result.base_type().is_composite() {
                if let Err(error) = result {
                    let mut report = crate::diagnostic::into_diagnostic(error)?;
                    let name = resolver.object_name(Oid::REGPROC, oid)?;
                    report.context.get_or_insert_with(|| format!(r#"SQL function "{name}" statement 1"#));
                    return Err(report.into());
                }
            }
            return result?.ok_or_else(sql_error::invalid_row);
        }
        let variables = block_parameters(resolver, &names, &def.args, args)?;
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(owner)?.with_notice(&notice);
        let mut notices = Notices::default();
        self.block_depth.set(depth + 1);
        let result =
            self.interpret_block(&ddl, source.as_bytes(), &mut notices, &mut None, variables, pending, Some((oid, &access.snapshot)), Vec::new(), None);
        self.block_depth.set(depth);
        self.notices.borrow_mut().extend(notices.0);
        if def.result.oid() == Oid::VOID {
            if !matches!(result?, None | Some(Datum::Void)) {
                return Err(sql_error::unsupported());
            }
            return Ok(ScalarValue::binary(Default::default()));
        }
        if def.result.is_composite() && !def.result.is_domain() && def.result.oid() != Oid::RECORD {
            let value = result?.ok_or_else(sql_error::unsupported)?;
            if matches!(value, Datum::Null | Datum::AbsentRow(_) | Datum::UnassignedRow(_)) {
                return Ok(ScalarValue::NULL);
            }
            let fields = resolver.composite_fields(def.result.oid())?;
            let valid = value.fields(resolver).is_ok_and(|actual| {
                actual.len() == fields.len() && actual.iter().zip(&fields)
                    .all(|((_, oid, _), (_, ty))| *oid == ty.oid())
            });
            if !valid {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                    "returned record type does not match expected record type").into());
            }
            return ScalarValue::from_bytes(&def.result, value.display(resolver)?.as_bytes())
                .map_err(|_| sql_error::invalid_row());
        }
        let mut output = Variable {
            modifier: -1,
            tableoid: None, ty: def.result.oid(),
            value: Datum::Null,
        };
        if let Err(error) = output.assign(resolver, result?.ok_or_else(sql_error::unsupported)?) {
            if !def.result.is_domain() { return Err(error); }
            let mut report = crate::diagnostic::into_diagnostic(error)?;
            let name = resolver.object_name(Oid::REGPROCEDURE, oid)?;
            report.context = Some(format!("PL/pgSQL function {name} while casting return value to function's return type"));
            return Err(report.into());
        }
        Ok(output.value.bind(resolver, output.ty)?.1)
    }

    pub(in crate::session) fn block_rows(
        &self, access: &Access<'_>, oid: Oid, args: &[ScalarValue], polymorphic: Option<Oid>,
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let depth = self.block_depth.get();
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded",
            ).into());
        }
        let resolver = access.resolver()?;
        let (source, names, mut def) = resolver.block_function(oid)?;
        specialize_parameters(&mut def, polymorphic)?;
        if let query::FunctionBody::SqlQuery { outputs, .. } = &def.body {
            if def.result.oid() == Oid::RECORD && !outputs.is_empty() {
                self.block_depth.set(depth + 1);
                let result = self.record_query(access, source.as_bytes(), &names, &def.args, outputs,
                    def.volatility, Some((args, pending)));
                self.block_depth.set(depth);
                let mut rows = result?;
                if !def.returns_set {
                    rows.truncate(1);
                    if rows.is_empty() { rows.push(vec![ScalarValue::NULL; outputs.len()]); }
                }
                return Ok(rows);
            }
        }
        if matches!(def.body, query::FunctionBody::SqlQuery { .. }) && def.returns_set {
            let probe = self.cancellation_probe();
            let control = self.nested_control(access.owner.ok_or_else(sql_error::unsupported)?, &probe)?;
            let mut rows = Vec::new();
            self.block_depth.set(depth + 1);
            let result = self.function_query(access, source.as_bytes(), &names, &def.args, &def.result,
                Some((args, control)), Some(&mut rows));
            self.block_depth.set(depth);
            result?;
            return Ok(rows);
        }
        let query::FunctionBody::Block { outputs, .. } = &def.body else {
            return Err(sql_error::invalid_row());
        };
        let mut variables = block_parameters(resolver, &names, &def.args, args)?;
        if (def.returns_set && outputs.is_empty() && def.result.builtin().is_some())
            || (!def.returns_set && !outputs.is_empty()) {
            for (name, ty) in outputs {
                variables.insert(name.clone(), Variable { ty: *ty, modifier: -1, tableoid: None, value: Datum::Null });
            }
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let notice = |message| self.function_notice(message);
            let ddl = self.ddl_context(owner)?.with_notice(&notice);
            let mut notices = Notices::default();
            let mut set = BlockOutput { fields: outputs, ty: def.result.oid(), rows: Vec::new(), retained: 0 };
            self.block_depth.set(depth + 1);
            let result = self.interpret_block(&ddl, source.as_bytes(), &mut notices, &mut None,
                variables, pending, Some((oid, &access.snapshot)), Vec::new(), Some(&mut set));
            self.block_depth.set(depth);
            self.notices.borrow_mut().extend(notices.0);
            if !matches!(result?, None | Some(Datum::Void)) {
                return Err(sql_error::unsupported());
            }
            return Ok(set.rows);
        }
        let program = parser::anonymous_block(source.as_bytes(), parser::StackBounds {
            low: 0, high: usize::MAX,
        }).ok_or_else(sql_error::unsupported)?;
        let sql = parser::block_row_query(&program).ok_or_else(sql_error::unsupported)?;
        let (parsed, types, parameters) = self.bind_block_sql(access.resolver()?, sql, &variables)?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let mode = if types.is_empty() { Parameters::Simple } else { Parameters::Prepared(&types) };
        let plan = compile_read(access, query, mode)?;
        if plan.columns().iter().map(|c| c.descriptor.sql_type.oid()).ne(outputs.iter().map(|(_, t)| *t)) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                "structure of query does not match function result type").into());
        }
        let mut rows = Vec::new();
        self.block_depth.set(depth + 1);
        let result = functions::Calls::new(self, access).evaluate(|eval| {
            plan.execute(&parameters, access, executor::ExecContext::default(), eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    rows.extend(batch);
                }
                Ok(())
            })
        });
        self.block_depth.set(depth);
        result?;
        Ok(rows)
    }

    pub(super) fn run_block(
        &self,
        ddl: &Ddl<'_>,
        source: &[u8],
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let result = self.interpret_block(ddl, source, notices, settings, BTreeMap::new(), Some(pending), None, Vec::new(), None)?;
        if !matches!(result, None | Some(Datum::Void)) {
            return Err(sql_error::syntax());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn interpret_block(
        &self,
        ddl: &Ddl<'_>,
        source: &[u8],
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
        variables: BTreeMap<String, Variable>,
        pending: Option<&mut crate::rows::DeferredChecks>,
        function: Option<(Oid, &engine::Snapshot)>,
        relations: Vec<crate::rows::CommonRows>,
        output: Option<&mut BlockOutput<'_>>,
    ) -> error::Result<Option<Datum>> {
        let program = parser::anonymous_block(
            source,
            parser::StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .ok_or_else(|| {
            sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "unsupported PL/pgSQL statement",
            )
        })?;
        let function = if let Some((oid, caller)) = function {
            let snapshot = self.instance.engine().catalog_snapshot(ddl.storage().transaction())?;
            let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
            let name = resolver.object_name(Oid::REGPROCEDURE, oid)?;
            let (_, volatility) = resolver.routine_result_and_volatility(oid)?;
            let read_only = volatility != sql_types::postgres::routines::Volatility::Volatile;
            Some(FunctionSource { name, body: source, caller_snapshot: read_only.then_some(caller) })
        } else { None };
        let mut frame = BlockFrame {
            output,
            cursor_names: Default::default(),
            function, relations,
            changes: BTreeMap::new(),
            variables,
            checks: pending.as_ref().map(|_| Default::default()),
            row_count: 0,
        };
        frame.set_found(false);
        let result = self.run_program(ddl, &program, notices, settings, &mut frame, 0, None)?;
        if let Some(output) = frame.output.filter(|o| !o.fields.is_empty()) {
            let snapshot = self.instance.engine().catalog_snapshot(ddl.storage().transaction())?;
            let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
            let row = output.fields.iter().map(|(name, ty)| {
                let var = frame.variables.get(name).ok_or_else(sql_error::invalid_row)?;
                Ok(var.value.bind(resolver, *ty)?.1)
            }).collect::<error::Result<Vec<_>>>()?;
            output.rows.push(row);
        }
        if let (Some(pending), Some(checks)) = (pending, frame.checks) {
            pending.append(checks.into_inner());
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_program(
        &self, ddl: &Ddl<'_>, program: &[BlockStatement], notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>, frame: &mut BlockFrame,
        depth: usize, caught: Option<&sql_error::Diagnostic>,
    ) -> error::Result<Option<Datum>> {
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::STATEMENT_TOO_COMPLEX,
                "stack depth limit exceeded").into());
        }
        let tx = ddl.storage().transaction();
        let probe = self.cancellation_probe();
        let control = self.nested_control(tx, &probe)?;
        // Revisit loop tests with a fresh snapshot, retaining the FOR input
        // from before the first iteration even if the body changes its source.
        enum Step<'a> {
            Run(&'a BlockStatement),
            Repeat(&'a BlockStatement),
            IntegerLoop(&'a str, std::ops::RangeInclusive<i32>, &'a [BlockStatement], Option<Variable>, bool),
            Rows(&'a [BlockTarget], BlockRows, &'a [BlockStatement]),
        }
        let mut stack = program.iter().rev().map(Step::Run).collect::<Vec<_>>();
        while let Some(step) = stack.pop() {
            // Publish prior notices before another command can invoke a
            // nested function, including one that exits through a handler.
            if !notices.0.is_empty() {
                self.notices.borrow_mut().append(&mut notices.0);
            }
            control.check()?;
            let snapshot = frame.function.as_ref().and_then(|f| f.caller_snapshot);
            let nested = NestedSql::new(self, tx, control).with_relations(&frame.relations).with_snapshot(snapshot);
            let mut access = self.access_for(Some(tx), None)?;
            if let Some(view) = snapshot {
                access.snapshot = view.clone();
            }
            let resolver = access.resolver()?;
            let statement = match step {
                Step::Run(statement) | Step::Repeat(statement) => statement,
                Step::IntegerLoop(name, mut range, body, shadowed, ran) => {
                    if let Some(value) = range.next() {
                        frame.variables.insert(name.into(), Variable { modifier: -1, tableoid: None, ty: Oid::INT4, value: Datum::Text(value.to_string()) });
                        stack.push(Step::IntegerLoop(name, range, body, shadowed, true));
                        stack.extend(body.iter().rev().map(Step::Run));
                    } else {
                        frame.set_found(ran);
                        frame.variables.remove(name);
                        if let Some(var) = shadowed { frame.variables.insert(name.into(), var); }
                    }
                    continue;
                }
                Step::Rows(names, mut rows, body) => {
                    if let Some(values) = rows.rows.next() {
                        let value = rows.record(resolver, Some(values))?;
                        frame.assign_into(resolver, names, value)?;
                        stack.push(Step::Rows(names, rows, body));
                        stack.extend(body.iter().rev().map(Step::Run));
                    } else {
                        frame.set_found(true);
                    }
                    continue;
                }
            };
            match statement {
                BlockStatement::Rethrow => {
                    return Err(caught.cloned().ok_or_else(sql_error::syntax)?.into());
                }
                BlockStatement::StackedConstraint(name) => {
                    let report = caught.ok_or_else(|| sql_error::Diagnostic::error(
                        sql_error::SqlState::STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER,
                        "GET STACKED DIAGNOSTICS cannot be used outside an exception handler"))?;
                    frame.variables.get_mut(name).ok_or_else(sql_error::syntax)?
                        .assign(resolver, Datum::Text(report.constraint.clone().unwrap_or_default()))?;
                }
                BlockStatement::Exception { body, condition, handler } => {
                    let expected = condition.as_deref().map(exception_state).transpose()?;
                    // Local variables survive a failed subtransaction. Writes,
                    // deferred checks and transactional settings do not.
                    let outer = frame.checks.as_mut().map(std::mem::take);
                    let previous = settings.clone();
                    let result = self.activity.constraints.attempt(|| {
                        self.instance.engine().with_savepoint(tx, || {
                            self.run_program(ddl, body, notices, settings, frame, depth + 1, caught)
                        })
                    });
                    let nested = std::mem::replace(&mut frame.checks, outer);
                    match result {
                        Ok(value) => {
                            if let (Some(checks), Some(nested)) = (&mut frame.checks, nested) {
                                checks.get_mut().append(nested.into_inner());
                            }
                            if value.is_some() { return Ok(value); }
                        }
                        Err(error) => {
                            // The handler can run DDL on a relation whose
                            // last event was just rolled back.
                            drop(nested);
                            *settings = previous;
                            // A failed transaction cannot run an exception handler.
                            // Retain the typed cause for the outer statement cleanup.
                            use error::transaction::Failure::{Deadlock, TimedOut, RollbackRequired, StaleWrite, StaleSchema};
                            if matches!(engine::transaction_failure(&error),
                                Some(Deadlock | TimedOut | RollbackRequired | StaleWrite | StaleSchema)) {
                                return Err(error);
                            }
                            let report = crate::diagnostic::into_diagnostic(error)?;
                            use sql_error::SqlState;
                            if expected.is_some_and(|state| state != report.state)
                                || matches!(report.state, SqlState::QUERY_CANCELED | SqlState::INTERNAL_ERROR
                                | SqlState::DEADLOCK_DETECTED | SqlState::SERIALIZATION_FAILURE)
                                || report.severity == sql_error::Severity::Fatal {
                                return Err(report.into());
                            }
                            let mut saved = Vec::new();
                            for (name, text) in [("sqlerrm", report.message.as_str()), ("sqlstate", report.state.code())] {
                                let old = frame.variables.insert(name.into(), Variable {
                                    modifier: -1,
                                    tableoid: None, ty: Oid::TEXT, value: Datum::Text(text.to_owned()),
                                });
                                saved.push((name, old));
                            }
                            let result = self.run_program(ddl, handler, notices, settings, frame, depth + 1, Some(&report));
                            for (name, old) in saved {
                                frame.variables.remove(name);
                                if let Some(old) = old { frame.variables.insert(name.into(), old); }
                            }
                            if let Some(value) = result? { return Ok(Some(value)); }
                        }
                    }
                }
                BlockStatement::Declare { offset, name, schema, ty, modifiers, array, row_type, type_of, initial } => {
                    // A local refcursor carries a portal name, not its row data.
                    // Resolve a local %TYPE in the invocation frame, after
                    // specializing polymorphic arguments. Copy the type and
                    // typmod only, never the referenced variable's value.
                    let reference = if *type_of {
                        if schema.is_some() || *array || !modifiers.is_empty() { return Err(sql_error::unsupported()); }
                        Some(frame.variables.get(ty).ok_or_else(|| sql_error::Diagnostic::error(
                            sql_error::SqlState::UNDEFINED_OBJECT, format!("variable \"{ty}\" does not exist")))?)
                    } else { None };
                    let cursor = ty == "refcursor" && !*array && !*row_type && !*type_of
                        && schema.as_deref().is_none_or(|s| s == "pg_catalog");
                    let oid = if cursor {
                        frame.cursor_names.insert(name.clone());
                        Some(Oid::TEXT)
                    } else if let Some(var) = reference {
                        Some(var.ty)
                    } else { resolver.type_oid(schema.as_deref(), ty)? };
                    let oid = oid.ok_or_else(|| {
                        sql_error::Diagnostic::error(
                            sql_error::SqlState::UNDEFINED_OBJECT,
                            format!("type \"{ty}\" does not exist"),
                        )
                    })?;
                    let modifier = match modifiers.as_slice() {
                        [] => reference.map_or(-1, |var| var.modifier),
                        [precision] | [precision, _] if oid == Oid::NUMERIC => {
                            let scale = modifiers.get(1).copied().unwrap_or_default();
                            SqlType::numeric((*precision).try_into()?, scale.try_into()?)
                                .ok_or_else(sql_error::unsupported)?.typmod()
                        }
                        [length] if matches!(oid, Oid::BPCHAR | Oid::VARCHAR) => {
                            let size = i32::try_from(*length)?.checked_add(4).ok_or_else(sql_error::unsupported)?;
                            SqlType::from_catalog(oid, size, oid.default_collation())
                                .ok_or_else(sql_error::unsupported)?.typmod()
                        }
                        _ => return Err(sql_error::unsupported()),
                    };
                    let oid = if *array {
                        resolver.array_type_oid(oid)?.ok_or_else(sql_error::unsupported)?
                    } else { oid };
                    let typed_row = *row_type || (oid.as_builtin().is_none()
                        && resolver.resolve_type(oid, -1, Oid::INVALID)?.is_composite());
                    let value = if typed_row {
                        Datum::Row(resolver.composite_fields(oid)?.into_iter()
                            .map(|(name, ty)| (name, ty, Datum::Null)).collect())
                    } else { Datum::Null };
                    let mut variable = Variable { modifier, tableoid: None, ty: oid, value };
                    if let Some(query) = initial {
                        let (source, value) = self.block_scalar(&access, query, frame, control)?;
                        variable.assign(resolver, value.for_assignment(resolver, source, oid)?)
                            .map_err(|err| frame.sql_error(err, SqlSite::Initialization(*offset)))?;
                        if !typed_row { variable.value.bind(resolver, oid)?; }
                    } else if !typed_row && !oid.is_builtin() && resolver.domain_type(oid)?.is_some() {
                        variable.assign(resolver, Datum::Null)
                            .map_err(|err| frame.sql_error(err, SqlSite::Initialization(*offset)))?;
                    }
                    if frame.variables.insert(name.clone(), variable).is_some() {
                        return Err(sql_error::syntax());
                    }
                }
                BlockStatement::OpenCursor { name, query } => {
                    let portal = match frame.cursor_name(name)? {
                        Some(value) => value,
                        None => {
                            let value = self.activity.cursors.borrow().unnamed();
                            frame.assign_variable(resolver, name, Oid::TEXT, Datum::Text(value.clone()))?;
                            value
                        }
                    };
                    self.activity.cursors.borrow_mut().begin(&portal, query)?;
                    let result = self.block_select(&access, query, None, control, frame);
                    self.activity.cursors.borrow_mut().finish_query(&portal, result)?;
                }
                BlockStatement::FetchCursor { name, targets } => {
                    let portal = frame.open_cursor_name(name)?;
                    if let Some(changes) = self.start_cursor(&portal, &access, control, frame.checks.as_ref())? {
                        *settings = Some(changes);
                    }
                    let mut rows = BlockRows::from_query(self.activity.cursors.borrow_mut().fetch_one(&portal)?)?;
                    let first = rows.rows.next();
                    frame.row_count = u64::from(first.is_some());
                    frame.set_found(first.is_some());
                    let value = rows.record(resolver, first)?;
                    frame.assign_into(resolver, targets, value)?;
                }
                BlockStatement::CloseCursor(name) => {
                    self.activity.cursors.borrow_mut().close(&frame.open_cursor_name(name)?)?;
                }
                BlockStatement::RowCount(name) => {
                    let target = frame.variables.get_mut(name).ok_or_else(sql_error::syntax)?;
                    target.assign(resolver, Datum::Text(frame.row_count.to_string()))?;
                    target.value.bind(resolver, target.ty)?;
                }
                BlockStatement::Perform { offset, query } => {
                    let rows = self.read_block_rows(&access, query, None, control, frame)
                        .map_err(|err| frame.sql_error(err, SqlSite::Perform(*offset, query)))?;
                    frame.row_count = rows.rows.len() as u64;
                    frame.set_found(frame.row_count > 0);
                }
                BlockStatement::Write { offset, query: source, into } => {
                    let mut execute = || {
                        let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                        let (parsed, types, parameters) = self.bind_block_sql(resolver, source, &frame.variables)?;
                        let crate::Statement::Write(write) = parsed.classify()? else {
                            return Err(sql_error::unsupported());
                        };
                        let mode = if types.is_empty() { Parameters::Simple } else { Parameters::Prepared(&types) };
                        nested.write(pending, write, (mode, &parameters)).map_err(|err| parsed.locate(err))
                    };
                    let (count, returned) = execute()
                        .map_err(|err| frame.sql_error(err, SqlSite::Statement(*offset, source)))?;
                    frame.row_count = count;
                    frame.set_found(count > 0);
                    if let Some((columns, rows)) = returned {
                        if into.is_empty() { return Err(sql_error::syntax()); }
                        if rows.len() > 1 {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::TOO_MANY_ROWS,
                                "query returned more than one row").into());
                        }
                        let mut output = BlockRows::from_query((columns, rows))?;
                        let values = output.rows.next();
                        let value = output.record(resolver, values)?;
                        frame.assign_into(resolver, into, value)?;
                    } else if !into.is_empty() {
                        return Err(sql_error::syntax());
                    }
                }
                BlockStatement::ExecuteInto { offset, query, into } => {
                    let Datum::Text(sql) = self.block_query(&access, query, frame, control)? else {
                        return Err(sql_error::unsupported());
                    };
                    let execute = || -> error::Result<_> {
                        let parsed = parse(sql.as_bytes(), self.compile_settings())?;
                        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
                            return Err(sql_error::unsupported());
                        };
                        nested.query(query, (Parameters::Simple, &[]), Some(1), frame.checks.as_ref())
                            .map_err(|err| parsed.locate(err))
                    };
                    let (columns, rows) = execute()
                        .map_err(|err| frame.sql_error(err, SqlSite::Execute(*offset, sql.as_bytes())))?;
                    let mut output = BlockRows::from_query((columns, rows))?;
                    let values = output.rows.next();
                    frame.row_count = u64::from(values.is_some());
                    frame.assign_into(resolver, into, output.record(resolver, values)?)?;
                }
                BlockStatement::Noop => {}
                BlockStatement::IntegerLoop { name, first, last, body } => {
                    let bound = |sql: &[u8], side: &str| -> error::Result<i32> {
                        match self.block_query(&access, sql, frame, control)? {
                            Datum::Text(text) => text.parse().map_err(|_| sql_error::invalid_row()),
                            Datum::Null => Err(sql_error::Diagnostic::error(
                                sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                                format!("{side} bound of FOR loop cannot be null"),
                            ).into()),
                            _ => Err(sql_error::invalid_row()),
                        }
                    };
                    let range = bound(first, "lower")?..=bound(last, "upper")?;
                    let shadowed = frame.variables.remove(name);
                    stack.push(Step::IntegerLoop(name, range, body, shadowed, false));
                }
                BlockStatement::Continue => {
                    // A pending WHILE statement may be a sibling, not the
                    // enclosing loop. Stop only at an active loop boundary.
                    while matches!(stack.last(), Some(Step::Run(_))) { stack.pop(); }
                    if stack.is_empty() {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                            "CONTINUE cannot be used outside a loop").into());
                    }
                }
                BlockStatement::ForQuery { names, dynamic, query, body } => {
                    for BlockTarget { name, field } in names {
                        let target = frame.variables.get(name).ok_or_else(sql_error::syntax)?;
                        if names.len() > 1 && field.is_none() && target.accepts_row() {
                            return Err(sql_error::syntax());
                        }
                    }
                    let rows = if *dynamic {
                        let text = match self.block_query(&access, query, frame, control)? {
                            Datum::Text(sql) => sql,
                            Datum::Null => return Err(sql_error::Diagnostic::error(
                                sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                                "query string argument of EXECUTE is null",
                            ).into()),
                            _ => return Err(sql_error::unsupported()),
                        };
                        // The generated statement has its own namespace. Only
                        // the expression producing the string references PL locals.
                        let parsed = parse(text.as_bytes(), self.compile_settings())?;
                        let params = (Parameters::Simple, &[] as &[ScalarValue]);
                        let result = match parsed.classify()? {
                            crate::Statement::Select { query, explain: None } => {
                                if snapshot.is_some() && query.node.contains_query_lock() {
                                    return Err(sql_error::unsupported());
                                }
                                nested.query(query, params, None, frame.checks.as_ref())
                            }
                            crate::Statement::Select { query, explain: Some(parser::query::ExplainFormat::AnalyzeCostsOff) }
                                if query.node.as_query().is_some() =>
                                    nested.analyze(query, params, frame.checks.as_ref()),
                            crate::Statement::Select { query, explain: Some(parser::query::ExplainFormat::AnalyzeCostsOff) }
                                if snapshot.is_none() => {
                                let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                                nested.write(pending, query.analyzed_write(), params)
                                    .and_then(|(_, rows)| rows.ok_or_else(sql_error::invalid_row))
                            }
                            crate::Statement::Write(write) if snapshot.is_none() => {
                                let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                                nested.write(pending, write, params)
                                    .and_then(|(_, rows)| rows.ok_or_else(sql_error::unsupported))
                            }
                            _ => return Err(sql_error::unsupported()),
                        };
                        BlockRows::from_query(result.map_err(|err| parsed.locate(err))?)?
                    } else {
                        self.read_block_rows(&access, query, None, control, frame)?
                    };
                    if rows.rows.len() == 0 {
                        frame.set_found(false);
                        frame.assign_into(resolver, names, rows.record(resolver, None)?)?;
                    } else {
                        stack.push(Step::Rows(names, rows, body));
                    }
                }
                BlockStatement::If { condition, .. } | BlockStatement::While { condition, .. } => {
                    let truth = match self.block_query(&access, condition, frame, control)? {
                        Datum::Null => false,
                        Datum::Text(s) if s == "t" || s == "true" => true,
                        Datum::Text(s) if s == "f" || s == "false" => false,
                        _ => return Err(sql_error::invalid_row()),
                    };
                    let branch = match statement {
                        BlockStatement::If { yes, no, .. } => if truth { yes } else { no },
                        BlockStatement::While { body, .. } if truth => {
                            stack.push(Step::Repeat(statement));
                            body
                        }
                        _ => continue,
                    };
                    stack.extend(branch.iter().rev().map(Step::Run));
                }
                BlockStatement::SelectInto { offset, names, query } => {
                    let mut rows = self.read_block_rows(&access, query, Some(1), control, frame)
                        .map_err(|err| frame.sql_error(err, SqlSite::Statement(*offset, query)))?;
                    let first = rows.rows.next();
                    frame.row_count = u64::from(first.is_some());
                    frame.set_found(first.is_some());
                    let value = rows.record(resolver, first)?;
                    frame.assign_into(resolver, names, value)?;
                }
                BlockStatement::AssignElement { span, name, index, query } => {
                    let assign = || -> error::Result<(Oid, Datum)> {
                        let variable = frame.variables.get(name).ok_or_else(sql_error::syntax)?;
                        let (ty, base) = variable.value.bind(resolver, variable.ty)?;
                        let array_type = ty.base_type().oid();
                        let element = array_type.array_element().ok_or_else(sql_error::unsupported)?;
                        let (_, key) = self.block_scalar(&access, index, frame, control)?;
                        let (_, key) = key.bind(resolver, Oid::INT4)?;
                        let (source, value) = self.block_scalar(&access, query, frame, control)?;
                        let (_, value) = value.for_assignment(resolver, source, element)?.bind(resolver, element)?;
                        let array = scalar::assign_array(
                            &base, array_type, engine::MAX_ROW_BYTES, std::iter::once(Ok((key, value))),
                        )?;
                        Ok((variable.ty, Datum::read(resolver, ty, array)?))
                    };
                    let (ty, value) = assign()
                        .map_err(|err| frame.sql_error(err, SqlSite::Assignment(*span, query)))?;
                    frame.assign_variable(resolver, name, ty, value)
                        .map_err(|err| frame.sql_error(err, SqlSite::Coercion(span.start)))?;
                }
                BlockStatement::AssignField { span, name, field, query } => {
                    let (ty, value) = self.block_scalar(&access, query, frame, control)
                        .map_err(|err| frame.sql_error(err, SqlSite::Assignment(*span, query)))?;
                    frame.assign_field(resolver, name, field, ty, value)
                        .map_err(|err| frame.sql_error(err, SqlSite::Assignment(*span, query)))?;
                }
                BlockStatement::Read { span, name, query } => {
                    let (ty, value) = self.block_scalar(&access, query, frame, control)
                        .map_err(|err| frame.sql_error(err, SqlSite::Assignment(*span, query)))?;
                    frame.assign_variable(resolver, name, ty, value)
                        .map_err(|err| frame.sql_error(err, SqlSite::Coercion(span.start)))?;
                }
                BlockStatement::Field {
                    name,
                    source,
                    field,
                } => {
                    let (_, ty, value) = frame.variables
                        .get(source)
                        .ok_or_else(sql_error::syntax)?
                        .value
                        .fields(resolver)?
                        .into_iter()
                        .find(|(n, _, _)| n == field)
                        .ok_or_else(|| sql_error::missing_record_field(source, field))?;
                    frame.assign_variable(resolver, name, ty, value.clone())?;
                }
                BlockStatement::Raise { offset, level, sqlstate, format, arguments, options } => {
                    use parser::RaiseLevel;
                    let mut chars = std::str::from_utf8(format)?.chars().peekable();
                    let mut args = arguments.into_iter();
                    let mut text = String::new();
                    while let Some(c) = chars.next() {
                        if c != '%' {
                            text.push(c);
                        } else if chars.next_if_eq(&'%').is_some() {
                            text.push('%');
                        } else {
                            let arg = args.next().ok_or_else(sql_error::syntax)?;
                            if let Some(local) = frame.variables.get(&std::str::from_utf8(arg)?.to_ascii_lowercase()) {
                                text.push_str(&local.value.format(resolver, Some(local.ty))?);
                            } else {
                                let query = [b"SELECT ".as_slice(), arg].concat();
                                let (ty, value) = self.block_scalar(&access, &query, frame, control)?;
                                text.push_str(&value.format(resolver, Some(ty))?);
                            }
                        }
                    }
                    if args.next().is_some() {
                        return Err(sql_error::syntax());
                    }
                    let mut state = sqlstate.as_deref().map(exception_state).transpose()?;
                    // A named condition defaults to its name. A format string
                    // has already supplied the message and cannot be replaced.
                    let mut has_message = sqlstate.is_none();
                    let mut constraint = None;
                    for (key, expr) in options {
                        let Datum::Text(value) = self.block_query(&access, expr, frame, control)? else {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                                "RAISE statement option cannot be null").into());
                        };
                        match key.as_str() {
                            "message" if !has_message => {
                                text = value;
                                has_message = true;
                            }
                            "errcode" if state.is_none() => state = Some(exception_state(&value)?),
                            "constraint" if constraint.is_none() => constraint = Some(value),
                            _ => return Err(sql_error::syntax()),
                        }
                    }
                    if *level == RaiseLevel::Exception {
                        let mut report = sql_error::Diagnostic::error(
                            state.unwrap_or(sql_error::SqlState::RAISE_EXCEPTION), text);
                        report.constraint = constraint;
                        if let Some(function) = &frame.function {
                            report.context = Some(function.location(*offset, "RAISE"));
                        }
                        return Err(report.into());
                    }
                    if *level == RaiseLevel::Warning {
                        notices.warning(state.unwrap_or(sql_error::SqlState::WARNING), text);
                    } else {
                        let severity = if *level == RaiseLevel::Info { "INFO" } else { "NOTICE" };
                        let state = state.unwrap_or(sql_error::SqlState::SUCCESSFUL_COMPLETION);
                        notices.0.push(super::super::Notice::new(severity, state, text));
                    }
                }
                BlockStatement::ReturnVoid => return Ok(Some(Datum::Void)),
                BlockStatement::ReturnRow { old } => {
                    let name = if *old { "old" } else { "new" };
                    let value = frame.variables.get(name).ok_or_else(sql_error::syntax)?;
                    return Ok(Some(if matches!(value.value, Datum::AbsentRow(_) | Datum::UnassignedRow(_)) {
                        Datum::Null
                    } else if frame.variables.contains_key("tg_op") {
                        Datum::ReturnedRow {
                            old: *old, changes: frame.changes.remove(name).unwrap_or_default(),
                        }
                    } else {
                        value.value.clone()
                    }));
                }
                BlockStatement::ReturnNext(name) => {
                    let set = frame.output.as_mut().ok_or_else(sql_error::unsupported)?;
                    let value = frame.variables.get(name).ok_or_else(sql_error::syntax)?.value.clone();
                    let mut output = Variable { ty: set.ty, modifier: -1, tableoid: None, value: Datum::Null };
                    output.assign(resolver, value)?;
                    set.push(output.value.bind(resolver, output.ty)?.1, control)?;
                }
                BlockStatement::ReturnQuery(query) => {
                    let rows = self.read_block_rows(&access, query, None, control, frame)?;
                    let set = frame.output.as_mut().ok_or_else(sql_error::unsupported)?;
                    if rows.columns.len() != 1 || rows.columns[0].1.oid() != set.ty {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                            "structure of query does not match function result type").into());
                    }
                    frame.row_count = rows.rows.len() as u64;
                    for mut row in rows.rows {
                        set.push(row.pop().ok_or_else(sql_error::invalid_row)?, control)?;
                    }
                    frame.set_found(frame.row_count != 0);
                }
                BlockStatement::Return { offset, query } => {
                    let value = self.block_query(&access, query, frame, control).map_err(|err| {
                        frame.sql_error(err, SqlSite::Return(*offset, query.strip_prefix(b"SELECT ").unwrap_or(query)))
                    })?;
                    if frame.variables.contains_key("tg_op") && matches!(value, Datum::Text(_)) {
                        let mut error = sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                            "cannot return non-composite value from function returning composite type");
                        error.context = frame.function.as_ref().map(|f| f.location(*offset, "RETURN"));
                        return Err(error.into());
                    }
                    return Ok(Some(value));
                }
                command @ (BlockStatement::Utility { .. } | BlockStatement::Execute { .. }) => {
                    let dynamic;
                    let sql = match command {
                        BlockStatement::Utility { query, .. } => query.as_slice(),
                        BlockStatement::Execute { query: expr, .. } => {
                            dynamic = self.block_query(&access, expr, frame, control)?;
                            match &dynamic {
                                Datum::Text(sql) => sql.as_bytes(),
                                Datum::Null => return Err(sql_error::Diagnostic::error(
                                    sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                                    "query string argument of EXECUTE is null",
                                ).into()),
                                _ => return Err(sql_error::unsupported()),
                            }
                        }
                        _ => unreachable!(),
                    };
                    // Only the command expression sees PL variables. Compile
                    // its result independently, against the same transaction.
                    let mut execute = || -> error::Result<u64> {
                        let parsed = parse(sql, self.compile_settings())?;
                        Ok(match parsed.classify()? {
                            crate::Statement::Ddl(command) => {
                                let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                                nested.utility(ddl, command, notices, settings, pending)
                                    .map_err(|err| parsed.locate(err))?;
                                0
                            }
                            crate::Statement::Session(crate::SessionCommand::Cursor(node)) => {
                                self.nested_cursor(node, sql, &access, control, frame.checks.as_ref(), settings)?
                            }
                            crate::Statement::Session(crate::SessionCommand::SetConstraints { names, deferred }) => {
                                let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                                nested.set_constraints(pending, &names, deferred)
                                    .map_err(|err| parsed.locate(err))?;
                                0
                            }
                            crate::Statement::Select { query, explain: None } => {
                                let (_, rows) = nested.query(query, (Parameters::Simple, &[]), None, frame.checks.as_ref())
                                    .map_err(|err| parsed.locate(err))?;
                                rows.len() as u64
                            }
                            crate::Statement::Write(write) => {
                                let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                                let (count, _) = nested.write(pending, write, (Parameters::Simple, &[]))
                                    .map_err(|err| parsed.locate(err))?;
                                count
                            }
                            _ => return Err(sql_error::unsupported()),
                        })
                    };
                    frame.row_count = execute().map_err(|err| {
                        let site = match command {
                            BlockStatement::Utility { offset, .. } => SqlSite::Statement(*offset, sql),
                            BlockStatement::Execute { offset, .. } => SqlSite::Execute(*offset, sql),
                            _ => unreachable!(),
                        };
                        frame.sql_error(err, site)
                    })?;
                }
            }
        }
        Ok(None)
    }
}
