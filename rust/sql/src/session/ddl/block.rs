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
use crate::session::{compile_read, functions, parse, Access, Parameters};
use catalog::{Oid, Resolver};
use parser::BlockStatement;
use sql_types::SqlType;
use std::{collections::BTreeMap, num::NonZeroUsize};
use values::{record, ScalarValue};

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
}

impl Datum {
    fn read(resolver: Resolver<'_, '_>, ty: SqlType, value: ScalarValue) -> error::Result<Self> {
        if value.is_null() {
            return Ok(Self::Null);
        }
        let text = scalar::postgres_text(&value, ty.builtin().unwrap_or(Oid::TEXT))?;
        Self::decode(resolver, ty, text, 0)
    }

    fn decode(resolver: Resolver<'_, '_>, ty: SqlType, text: String, depth: usize) -> error::Result<Self> {
        if ty.builtin().is_some() {
            return Ok(Self::Text(text));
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

    fn fields(&self, resolver: Resolver<'_, '_>) -> error::Result<Vec<(String, &Self)>> {
        match self {
            Self::Row(fields) => Ok(fields.iter().map(|(n, _, v)| (n.clone(), v)).collect()),
            Self::Named(oid, fields) => Ok(resolver
                .composite_slots(*oid)?
                .into_iter()
                .enumerate()
                .filter_map(|(i, slot)| {
                    slot.map(|(name, _)| (name, fields.get(i).unwrap_or(&Self::Null)))
                })
                .collect()),
            _ => Err(sql_error::unsupported()),
        }
    }

    fn display(&self, resolver: Resolver<'_, '_>) -> error::Result<String> {
        match self {
            Self::Null | Self::AbsentRow(_) => Ok("<NULL>".into()),
            Self::Text(s) => Ok(s.clone()),
            _ => {
                let mut out = vec![b'('];
                for (i, (_, value)) in self.fields(resolver)?.into_iter().enumerate() {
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

#[derive(Default)]
struct BlockFrame {
    function: Option<(String, Vec<usize>)>,
    // Keep only changed transition fields. Untouched columns retain their
    // exact physical values rather than round-tripping through PL text.
    changes: BTreeMap<String, BTreeMap<String, ScalarValue>>,
    variables: BTreeMap<String, Variable>,
    checks: Option<std::cell::RefCell<crate::rows::DeferredChecks>>,
    row_count: u64,
}

impl BlockFrame {
    fn set_found(&mut self, found: bool) {
        self.variables.insert("found".into(), Variable {
            ty: Oid::BOOL, value: Datum::Text(found.to_string()),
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

struct Variable {
    ty: Oid,
    value: Datum,
}

impl Datum {
    fn bind(&self, oid: Oid) -> error::Result<(SqlType, ScalarValue)> {
        let ty = Oid::as_builtin(oid).ok_or_else(sql_error::unsupported)?;
        let value = match self {
            Datum::Null => ScalarValue::NULL,
            Datum::Text(text) => scalar::postgres_input(text.clone(), ty, -1)?,
            _ => return Err(sql_error::unsupported()),
        };
        Ok((ty.sql_type(), value))
    }
}

impl Variable {
    fn bind(&self) -> error::Result<(SqlType, ScalarValue)> {
        self.value.bind(self.ty)
    }

    fn accepts_row(&self) -> bool {
        self.ty == Oid::RECORD || matches!(self.value, Datum::Row(_) | Datum::Named(..))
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

    fn assign(&mut self, value: Datum) -> error::Result<()> {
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
                        value.bind(ty.oid())?;
                    }
                    next.push((name.clone(), ty.clone(), value));
                }
                *fields = next;
                return Ok(());
            }
        }
        let valid = match &value {
            Datum::Void | Datum::AbsentRow(_) | Datum::ReturnedRow { .. } => false,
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

fn assign_into(resolver: Resolver<'_, '_>, variables: &mut BTreeMap<String, Variable>, names: &[String], value: Datum) -> error::Result<()> {
    if let [name] = names {
        let target = variables.get_mut(name).ok_or_else(sql_error::syntax)?;
        if target.accepts_row() {
            target.prepare_fields(resolver)?;
            target.assign(value)?;
            return Ok(());
        }
    }
    let Datum::Row(fields) = value else { return Err(sql_error::invalid_row()) };
    let mut fields = fields.into_iter();
    // Non-STRICT SELECT INTO pads missing columns with NULL.
    for name in names {
        let value = fields.next().map_or(Datum::Null, |(_, _, value)| value);
        variables.get_mut(name).ok_or_else(sql_error::syntax)?.assign(value)?;
    }
    Ok(())
}

fn block_parameters(
    resolver: Resolver<'_, '_>, names: &[String], types: &[SqlType], args: &[ScalarValue],
) -> error::Result<BTreeMap<String, Variable>> {
    if types.len() != args.len() {
        return Err(sql_error::invalid_row());
    }
    let mut variables = BTreeMap::new();
    for (i, (ty, value)) in types.iter().zip(args).enumerate() {
        let value = Datum::read(resolver, ty.clone(), value.clone())?;
        if let Some(name) = names.get(i).filter(|s| !s.is_empty()) {
            variables.insert(name.clone(), Variable { ty: ty.oid(), value: value.clone() });
        }
        variables.insert(format!("${}", i + 1), Variable { ty: ty.oid(), value });
    }
    Ok(variables)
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
        for (name, var) in variables {
            if let Datum::Named(oid, values) = &var.value {
                names.push((name.as_str(), None));
                locals.push((*oid, &var.value));
                for (i, slot) in layouts[oid].iter().enumerate() {
                    if let Some((field, ty)) = slot {
                        names.push((name.as_str(), Some(field.as_str())));
                        locals.push((ty.oid(), values.get(i).unwrap_or(&Datum::Null)));
                    }
                }
            } else if let Datum::Row(fields) | Datum::AbsentRow(fields) = &var.value {
                if var.ty != Oid::RECORD {
                    names.push((name.as_str(), None));
                    locals.push((var.ty, &var.value));
                }
                for (field, ty, value) in fields {
                    names.push((name.as_str(), Some(field.as_str())));
                    locals.push((ty.oid(), value));
                }
            } else if var.ty.as_builtin().is_some_and(|ty| !ty.pseudo()) {
                names.push((name.as_str(), None));
                locals.push((var.ty, &var.value));
            }
        }
        let mut parameters = Vec::new();
        let mut types = Vec::new();
        for index in parsed.bind_locals(&names)? {
            let (oid, value) = locals[index];
            let (ty, value) = match value {
                Datum::Named(..) | Datum::Row(_) | Datum::AbsentRow(_) => {
                    let ty = resolver.resolve_type(oid, -1, Oid::INVALID)?;
                    let raw = if matches!(value, Datum::AbsentRow(_)) {
                        ScalarValue::NULL
                    } else {
                        ScalarValue::from_bytes(&ty, value.display(resolver)?.as_bytes()).map_err(|_| sql_error::invalid_row())?
                    };
                    (ty, raw)
                }
                _ => value.bind(oid)?,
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
        first_only: bool,
        control: executor::ExecContext<'_>,
        frame: &BlockFrame,
    ) -> error::Result<BlockRows> {
        let (parsed, types, parameters) = self.bind_block_sql(access.resolver()?, source, &frame.variables)?;
        let mode = if types.is_empty() {
            Parameters::Simple
        } else {
            Parameters::Prepared(&types)
        };
        let crate::Statement::Select {
            query,
            explain: None,
        } = parsed.classify()?
        else {
            return Err(sql_error::unsupported());
        };
        if access.statement.is_none() && query.node.contains_query_lock() {
            return self.locking_block_rows(access, source, first_only, control, frame);
        }
        if query.node.requires_cte_materialization() {
            let checks = frame.checks.as_ref().ok_or_else(sql_error::unsupported)?;
            let (output, mut rows) = self.with_block_writer(access, |writer| {
                self.execute_writable_query(access, writer, control, &mut checks.borrow_mut(), query, (mode, &parameters))
            }).map_err(|err| parsed.locate(err))?;
            let columns = output.into_iter().map(|column| {
                Ok((String::from_utf8(column.name).map_err(|_| sql_error::invalid_row())?, column.descriptor.sql_type))
            }).collect::<error::Result<Vec<_>>>()?;
            if first_only { rows.truncate(1); }
            return Ok(BlockRows { columns, rows: rows.into_iter() });
        }
        let plan = compile_read(access, query, mode).map_err(|err| parsed.locate(err))?;
        let columns = plan.columns().iter().map(|column| {
            Ok((std::str::from_utf8(&column.name)?.to_owned(), column.descriptor.sql_type.clone()))
        }).collect::<error::Result<Vec<_>>>()?;
        let functions = functions::Calls::new(self, access);
        let functions = match &frame.checks {
            Some(checks) => functions.with_checks(checks),
            None => functions,
        };
        let mut rows = Vec::new();
        let size = if first_only { NonZeroUsize::MIN } else { NonZeroUsize::new(64).unwrap() };
        functions.evaluate(|eval| {
            plan.execute(&parameters, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(size)? {
                    rows.extend(batch);
                    if first_only { break; }
                }
                Ok(())
            })
        })?;
        Ok(BlockRows { columns, rows: rows.into_iter() })
    }

    /// A PL statement owns its retry boundary. A conflict must not replay
    /// writes performed by earlier statements in the same function.
    fn locking_block_rows(
        &self, access: &Access<'_>, source: &[u8], first_only: bool,
        control: executor::ExecContext<'_>, frame: &BlockFrame,
    ) -> error::Result<BlockRows> {
        let tx = access.owner.ok_or_else(sql_error::unsupported)?;
        let engine = access.instance.engine();
        let started = std::time::Instant::now();
        loop {
            control.check()?;
            let statement = engine.begin_statement(tx)?;
            let attempt = (|| {
                let mut nested = access.with_common(access.common);
                nested.statement = Some(&statement);
                nested.snapshot = engine.statement_snapshot(&statement)?;
                self.read_block_rows(&nested, source, first_only, control, frame)
            })();
            engine.end_statement(tx, &statement, attempt.is_err())?;
            match attempt {
                Err(ref err) if err.is::<engine::RowConflict>() => {
                    if let Some(engine::RowConflict(Some(watch))) = err.downcast_ref() {
                        let (remaining, expired) = tx.wait_limit(started);
                        if !tx.wait_interruptible(remaining, |timeout| watch.wait(timeout))? {
                            return Err(expired.into());
                        }
                    }
                }
                Err(ref err) if tx.isolation() == engine::Isolation::ReadCommitted
                    && engine::transaction_failure(err) == Some(error::transaction::Failure::StaleWrite) => {}
                other => return other,
            }
        }
    }

    fn block_query(
        &self,
        access: &Access<'_>,
        source: &[u8],
        frame: &BlockFrame,
        control: executor::ExecContext<'_>,
    ) -> error::Result<Datum> {
        let mut result = self.read_block_rows(access, source, true, control, frame)?;
        let values = result.rows.next();
        if values.is_none() {
            return Ok(Datum::Null);
        }
        let row = result.record(access.resolver()?, values)?;
        if let Datum::Row(mut fields) = row {
            if let [(_, _, value)] = fields.as_mut_slice() {
                return Ok(std::mem::replace(value, Datum::Null));
            }
        }
        Err(sql_error::unsupported())
    }

    /// Run a user routine after acquiring the RI probe snapshot. Earlier
    /// AFTER triggers and operations inside the routine share the same tx.
    pub(crate) fn reference_function(
        &self, tx: &engine::Transaction, oid: Oid, args: &[ScalarValue], pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<ScalarValue> {
        let access = Access {
            statement: None, path: self.search_path(), prepared: Some(&self.statements),
            settings: Some((self.config.as_ref(), &self.settings)), statement_settings: None,
            bindings: Default::default(), common: &[], owner: Some(tx), reads: None,
            instance: &self.instance, snapshot: self.instance.engine().catalog_snapshot(tx)?,
        };
        let resolver = access.resolver()?;
        let def = resolver.cast_function(oid)?;
        if let query::FunctionBody::Expression(expr) = &def.body {
            let columns = (1..=args.len() as u64).collect::<Vec<_>>();
            return crate::compile_row_expression(expr, &columns)?.evaluate(args);
        }
        self.call_block(&access, oid, args, Some(pending))
    }

    pub(in crate::session) fn call_block(
        &self,
        access: &Access<'_>,
        oid: Oid,
        args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let owner = access.owner.ok_or_else(sql_error::unsupported)?;
        let depth = self.block_depth.get();
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                "stack depth limit exceeded",
            )
            .into());
        }
        let resolver = access.resolver()?;
        let (source, names, def) = resolver.block_function(oid)?;
        if matches!(def.body, query::FunctionBody::SqlQuery { .. }) {
            let control = self.block_control(owner, std::time::Instant::now())?;
            self.block_depth.set(depth + 1);
            let result = self.function_query(access, source.as_bytes(), &names, &def.args, &def.result, Some((args, control)));
            self.block_depth.set(depth);
            return result?.ok_or_else(sql_error::invalid_row);
        }
        if owner.is_read_only() {
            return Err(super::TxFailure::ReadOnly.into());
        }
        let variables = block_parameters(resolver, &names, &def.args, args)?;
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(owner)?.with_notice(&notice);
        let mut notices = Notices::default();
        self.block_depth.set(depth + 1);
        let result =
            self.interpret_block(&ddl, source.as_bytes(), &mut notices, &mut None, variables, pending, Some(oid));
        self.block_depth.set(depth);
        self.notices.borrow_mut().extend(notices.0);
        if def.result.oid() == Oid::VOID {
            if !matches!(result?, None | Some(Datum::Void)) {
                return Err(sql_error::unsupported());
            }
            return Ok(ScalarValue::binary(Default::default()));
        }
        let mut output = Variable {
            ty: def.result.oid(),
            value: Datum::Null,
        };
        output.assign(result?.ok_or_else(sql_error::unsupported)?)?;
        Ok(output.bind()?.1)
    }

    pub(in crate::session) fn block_rows(
        &self, access: &Access<'_>, oid: Oid, args: &[ScalarValue],
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let depth = self.block_depth.get();
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED, "stack depth limit exceeded",
            ).into());
        }
        let resolver = access.resolver()?;
        let (source, names, def) = resolver.block_function(oid)?;
        let query::FunctionBody::Block { outputs, .. } = &def.body else {
            return Err(sql_error::invalid_row());
        };
        let variables = block_parameters(resolver, &names, &def.args, args)?;
        let program = parser::anonymous_block(source.as_bytes(), parser::StackBounds {
            low: 0, high: usize::MAX,
        }).ok_or_else(sql_error::unsupported)?;
        let [BlockStatement::ReturnQuery(sql)] = program.as_slice() else {
            return Err(sql_error::unsupported());
        };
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
        let result = self.interpret_block(ddl, source, notices, settings, BTreeMap::new(), Some(pending), None)?;
        if !matches!(result, None | Some(Datum::Void)) {
            return Err(sql_error::syntax());
        }
        Ok(())
    }

    fn row_records(
        resolver: Resolver<'_, '_>, table: &catalog::Relation,
        old: Option<&[ScalarValue]>, new: Option<&[ScalarValue]>,
    ) -> error::Result<BTreeMap<String, Variable>> {
        let mut variables = BTreeMap::new();
        let ty = resolver.relation_type_oid(table.oid())?;
        for (name, values) in [("old", old), ("new", new)] {
            let mut fields = Vec::new();
            for (slot, column) in table.codec().columns().iter().enumerate() {
                if column.visibility != catalog_types::ColumnVisibility::Visible { continue; }
                let ty = column.column_type.sql_type.clone();
                let raw = values.map_or(ScalarValue::NULL, |values| values[slot].clone());
                let value = Datum::read(resolver, ty.clone(), raw)?;
                fields.push((std::str::from_utf8(&column.name)?.to_owned(), ty, value));
            }
            let value = if values.is_some() { Datum::Row(fields) } else { Datum::AbsentRow(fields) };
            variables.insert(name.to_owned(), Variable { ty, value });
        }
        Ok(variables)
    }

    pub(super) fn validate_row_condition(
        &self, tx: &engine::Transaction, table: &catalog::Relation, event: i64, condition: &str,
    ) -> error::Result<()> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
        let mut records = Self::row_records(resolver, table, None, None)?;
        if event & 8 != 0 { records.remove("new"); }
        if event & 4 != 0 { records.remove("old"); }
        self.row_condition(tx, condition, &records, true).map(|_| ())
    }

    // Bind against the transition records at CREATE time without executing
    // volatile functions. Each firing sees the current candidate and GUCs.
    fn row_condition(
        &self, tx: &engine::Transaction, condition: &str,
        records: &BTreeMap<String, Variable>, validate_only: bool,
    ) -> error::Result<bool> {
        let access = Access {
            prepared: Some(&self.statements),
            statement: None, path: self.search_path(), settings: Some((self.config.as_ref(), &self.settings)),
            statement_settings: None,
            bindings: Default::default(), common: &[], owner: Some(tx), reads: None, instance: &self.instance,
            snapshot: self.instance.engine().catalog_snapshot(tx)?,
        };
        let sql = format!("SELECT ({condition}\n)");
        let (parsed, types, parameters) = self.bind_block_sql(access.resolver()?, sql.as_bytes(), records)?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let plan = compile_read(&access, query, Parameters::Prepared(&types))?;
        if plan.columns()[0].descriptor.sql_type.builtin() != Some(sql_types::Oid::BOOL) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                "argument of WHEN must be type boolean").into());
        }
        if validate_only { return Ok(false); }
        let functions = functions::Calls::new(self, &access);
        let mut matches = false;
        functions.evaluate(|eval| {
            plan.execute(&parameters, &access, Default::default(), eval, |mut batches| {
                let batch = batches.next_batch(NonZeroUsize::MIN)?.ok_or_else(sql_error::invalid_row)?;
                matches = batch[0][0].as_i64().map_err(scalar::Error::from)? == Some(1);
                Ok(())
            })
        })?;
        Ok(matches)
    }

    pub(crate) fn after_row_condition(
        &self, tx: &engine::Transaction, table: &catalog::Relation,
        old: Option<&[ScalarValue]>, new: Option<&[ScalarValue]>, condition: &str,
    ) -> error::Result<bool> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
        self.test_row_condition(tx, resolver, table, condition, old, new)
    }

    // WHEN references see expanded virtual fields, but the transition
    // record passed to a trigger function contains only stored values.
    fn test_row_condition(
        &self, tx: &engine::Transaction, resolver: Resolver<'_, '_>,
        table: &catalog::Relation, condition: &str,
        old: Option<&[ScalarValue]>, new: Option<&[ScalarValue]>,
    ) -> error::Result<bool> {
        let mut records = Self::row_records(resolver, table, old, new)?;
        if !table.virtual_columns().is_empty() {
            let source = format!("SELECT ({condition}\n)");
            let parsed = parse(source.as_bytes(), self.compile_settings())?;
            let crate::Statement::Select { query, .. } = parsed.classify()? else { return Err(sql_error::syntax()) };
            let slots = table.codec().columns().iter().map(|c| c.id).collect::<Vec<_>>();
            for (name, image) in [("old", old), ("new", new)] {
                let Some(values) = image else { continue };
                let Some(Variable { value: Datum::Row(fields), .. }) = records.get_mut(name) else { continue };
                for (field, ty, value) in fields {
                    let Some(column) = table.codec().columns().iter().find(|c| c.name == field.as_bytes()) else { continue };
                    let Some(expr) = table.virtual_columns().expression(column.id) else { continue };
                    if query.node.find_row_reference(name.as_bytes(), |n| n == field.as_bytes()).is_some() {
                        let raw = codegen::row_expression(expr, &slots)?.evaluate(values)?;
                        *value = Datum::read(resolver, ty.clone(), raw)?;
                    }
                }
            }
        }
        self.row_condition(tx, condition, &records, false)
    }

    /// BEFORE may rewrite or cancel the operation. AFTER runs against
    /// captured images at statement end and ignores the returned value.
    pub(crate) fn row_blocks<'a>(
        &self, tx: &engine::Transaction, table: &catalog::Relation, queued: Option<&[usize]>,
        old: Option<&'a [ScalarValue]>, new: Option<&'a [ScalarValue]>, assigned: &[u64],
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<Option<std::borrow::Cow<'a, [ScalarValue]>>> {
        use catalog::{TriggerEvent, TriggerProgram};
        use std::borrow::Cow;
        let (event, op, input) = match (old, new) {
            (Some(_), Some(row)) => (TriggerEvent::Update, "UPDATE", row),
            (Some(row), None) => (TriggerEvent::Delete, "DELETE", row),
            (None, Some(row)) => (TriggerEvent::Insert, "INSERT", row),
            (None, None) => return Err(sql_error::invalid_row()),
        };
        let mut candidate = Cow::Borrowed(input);
        let before = queued.is_none();
        if before && new.is_some() && table.row_triggers(event).any(|trigger| trigger.before()) {
            for (slot, column) in table.codec().columns().iter().enumerate() {
                if column.generated {
                    candidate.to_mut()[slot] = ScalarValue::NULL;
                }
            }
        }
        for (index, trigger) in table.row_triggers(event).enumerate() {
            if let Some(queued) = queued {
                if queued.binary_search(&index).is_err() { continue; }
            } else if !trigger.before() { continue; }
            if before && old.is_some() && new.is_some() && !trigger.columns.is_empty() && !trigger.columns.iter().any(|id| assigned.contains(id)) {
                continue;
            }
            if matches!(trigger.program, TriggerProgram::SuppressRedundantUpdates) {
                if old == Some(candidate.as_ref()) { return Ok(None); }
                continue;
            }
            let TriggerProgram::Block(source) = &trigger.program else {
                if before && new.is_none() { return Ok(None); }
                continue;
            };
            let depth = self.block_depth.get();
            if depth >= 16 {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "stack depth limit exceeded").into());
            }
            let snapshot = self.instance.engine().catalog_snapshot(tx)?;
            let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
            if let Some(condition) = trigger.condition.as_ref().filter(|_| before) {
                if !self.test_row_condition(tx, resolver, table, condition, old, new.map(|_| candidate.as_ref()))? {
                    continue;
                }
            }
            let mut variables = Self::row_records(resolver, table, old, new.map(|_| candidate.as_ref()))?;
            let mut define = |name: String, text: &str| {
                variables.insert(name, Variable { ty: Oid::TEXT, value: Datum::Text(text.to_owned()) });
            };
            define("tg_name".into(), &trigger.name);
            define("tg_op".into(), op);
            define("tg_relname".into(), &table.name);
            define("tg_table_name".into(), &table.name);
            define("tg_table_schema".into(), &table.schema_name);
            define("tg_level".into(), "ROW");
            define("tg_when".into(), if before { "BEFORE" } else { "AFTER" });
            for (i, arg) in trigger.arguments.iter().enumerate() {
                define(format!("tg_argv[{i}]"), arg);
            }
            let ddl = self.ddl_context(tx)?.within_statement(table.oid());
            let mut notices = Notices::default();
            self.block_depth.set(depth + 1);
            let result = self.interpret_block(&ddl, source.as_bytes(), &mut notices, &mut None, variables, Some(pending), None);
            self.block_depth.set(depth);
            self.notices.borrow_mut().extend(notices.0);
            let returned = result?;
            if !before { continue; }
            match returned {
                Some(Datum::ReturnedRow { old: false, .. }) if new.is_none() => return Ok(None),
                Some(Datum::ReturnedRow { old: restore, changes }) => {
                    if restore {
                        let Some(original) = old else { return Ok(None) };
                        candidate = Cow::Borrowed(original);
                    }
                    for (name, value) in changes {
                        let slot = table.codec().columns().iter()
                            .position(|c| c.name == name.as_bytes() && c.visibility == catalog_types::ColumnVisibility::Visible)
                            .ok_or_else(|| sql_error::undefined_column(name.as_bytes()))?;
                        if !table.codec().is_virtual(slot) && !(old.is_some() && table.codec().columns()[slot].generated) {
                            candidate.to_mut()[slot] = value;
                        }
                    }
                }
                Some(Datum::Named(oid, values)) if oid == resolver.relation_type_oid(table.oid())? => {
                    let slots = resolver.composite_slots(oid)?;
                    let mut fields = values.into_iter().zip(slots).filter_map(|(v, slot)| slot.map(|_| v));
                    for (i, column) in table.codec().columns().iter().enumerate() {
                        if column.visibility != catalog_types::ColumnVisibility::Visible { continue; }
                        let value = fields.next().ok_or_else(sql_error::invalid_row)?;
                        let ty = &column.column_type.sql_type;
                        candidate.to_mut()[i] = match value {
                            Datum::Null => ScalarValue::NULL,
                            Datum::Text(text) => scalar::postgres_input(text,
                                ty.builtin().ok_or_else(sql_error::unsupported)?, ty.typmod())?,
                            _ => return Err(sql_error::unsupported()),
                        };
                    }
                    if fields.next().is_some() { return Err(sql_error::invalid_row()); }
                }
                Some(Datum::Null) => return Ok(None),
                _ => return Err(sql_error::unsupported()),
            }
        }
        Ok(Some(candidate))
    }

    pub(super) fn run_truncate_block(
        &self, tx: &engine::Transaction, table: &catalog::Relation, source: &str,
        before: bool, args: &[String], pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let mut variables = BTreeMap::new();
        let mut define = |name: String, value: &str| {
            variables.insert(name, Variable { ty: Oid::TEXT, value: Datum::Text(value.into()) });
        };
        define("tg_table_name".into(), &table.name);
        define("tg_table_schema".into(), &table.schema_name);
        define("tg_op".into(), "TRUNCATE");
        define("tg_level".into(), "STATEMENT");
        define("tg_when".into(), if before { "BEFORE" } else { "AFTER" });
        for (i, arg) in args.iter().enumerate() {
            define(format!("tg_argv[{i}]"), arg);
        }
        let ddl = self.ddl_context(tx)?.within_statement(table.oid());
        let mut notices = Notices::default();
        let result = self.interpret_block(&ddl, source.as_bytes(), &mut notices, &mut None,
            variables, Some(pending), None);
        self.notices.borrow_mut().extend(notices.0);
        match result? {
            Some(Datum::Null) => Ok(()),
            _ => Err(sql_error::unsupported()),
        }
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
        function: Option<Oid>,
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
        let function = if let Some(oid) = function {
            let snapshot = self.instance.engine().catalog_snapshot(ddl.storage().transaction())?;
            let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
            let name = resolver.object_name(Oid::REGPROCEDURE, oid)?;
            let lines = source.iter().enumerate().filter_map(|(i, &b)| (b == b'\n').then_some(i)).collect();
            Some((name, lines))
        } else { None };
        let mut frame = BlockFrame {
            function,
            changes: BTreeMap::new(),
            variables,
            checks: pending.as_ref().map(|_| Default::default()),
            row_count: 0,
        };
        frame.set_found(false);
        let result = self.run_program(ddl, &program, notices, settings, &mut frame, std::time::Instant::now(), 0, None)?;
        if let (Some(pending), Some(checks)) = (pending, frame.checks) {
            pending.append(checks.into_inner());
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_program(
        &self, ddl: &Ddl<'_>, program: &[BlockStatement], notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>, frame: &mut BlockFrame,
        started: std::time::Instant, depth: usize, caught: Option<&sql_error::Diagnostic>,
    ) -> error::Result<Option<Datum>> {
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                "stack depth limit exceeded").into());
        }
        let tx = ddl.storage().transaction();
        // Revisit loop tests with a fresh snapshot, retaining the FOR input
        // from before the first iteration even if the body changes its source.
        enum Step<'a> {
            Run(&'a BlockStatement),
            Repeat(&'a BlockStatement),
            IntegerLoop(&'a str, std::ops::RangeInclusive<i32>, &'a [BlockStatement], Option<Variable>),
            Rows(&'a [String], BlockRows, &'a [BlockStatement]),
        }
        let mut stack = program.iter().rev().map(Step::Run).collect::<Vec<_>>();
        while let Some(step) = stack.pop() {
            let control = self.block_control(tx, started)?;
            let access = Access {
                statement: None,
                path: self.search_path(),
                prepared: Some(&self.statements),
                settings: Some((self.config.as_ref(), &self.settings)),
                statement_settings: None,
                bindings: Default::default(),
                common: &[],
                owner: Some(tx),
                reads: None,
                instance: &self.instance,
                snapshot: self.instance.engine().catalog_snapshot(tx)?,
            };
            let resolver = access.resolver()?;
            let statement = match step {
                Step::Run(statement) | Step::Repeat(statement) => statement,
                Step::IntegerLoop(name, mut range, body, shadowed) => {
                    if let Some(value) = range.next() {
                        frame.variables.insert(name.into(), Variable { ty: Oid::INT4, value: Datum::Text(value.to_string()) });
                        stack.push(Step::IntegerLoop(name, range, body, shadowed));
                        stack.extend(body.iter().rev().map(Step::Run));
                    } else {
                        frame.set_found(range.start() <= range.end());
                        frame.variables.remove(name);
                        if let Some(var) = shadowed { frame.variables.insert(name.into(), var); }
                    }
                    continue;
                }
                Step::Rows(names, mut rows, body) => {
                    if let Some(values) = rows.rows.next() {
                        let value = rows.record(resolver, Some(values))?;
                        assign_into(resolver, &mut frame.variables, names, value)?;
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
                        .assign(Datum::Text(report.constraint.clone().unwrap_or_default()))?;
                }
                BlockStatement::Exception { body, condition, handler } => {
                    let expected = condition.as_deref().map(exception_state).transpose()?;
                    // Local variables survive a failed subtransaction. Writes,
                    // deferred checks and transactional settings do not.
                    let mut outer = frame.checks.as_mut().map(std::mem::take);
                    let previous = settings.clone();
                    let result = self.instance.engine().with_savepoint(tx, || {
                        self.run_program(ddl, body, notices, settings, frame, started, depth + 1, caught)
                    });
                    std::mem::swap(&mut outer, &mut frame.checks);
                    match result {
                        Ok(value) => {
                            if let (Some(checks), Some(nested)) = (&mut frame.checks, outer) {
                                checks.get_mut().append(nested.into_inner());
                            }
                            if value.is_some() { return Ok(value); }
                        }
                        Err(error) => {
                            *settings = previous;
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
                                    ty: Oid::TEXT, value: Datum::Text(text.to_owned()),
                                });
                                saved.push((name, old));
                            }
                            let result = self.run_program(ddl, handler, notices, settings, frame, started, depth + 1, Some(&report));
                            for (name, old) in saved {
                                frame.variables.remove(name);
                                if let Some(old) = old { frame.variables.insert(name.into(), old); }
                            }
                            if let Some(value) = result? { return Ok(Some(value)); }
                        }
                    }
                }
                BlockStatement::Declare { name, schema, ty, row_type, initial } => {
                    let oid = resolver.type_oid(schema.as_deref(), ty)?.ok_or_else(|| {
                        sql_error::Diagnostic::error(
                            sql_error::SqlState::UNDEFINED_OBJECT,
                            format!("type \"{ty}\" does not exist"),
                        )
                    })?;
                    let typed_row = *row_type || (oid.as_builtin().is_none()
                        && resolver.resolve_type(oid, -1, Oid::INVALID)?.is_composite());
                    let value = if typed_row {
                        Datum::Row(resolver.composite_fields(oid)?.into_iter()
                            .map(|(name, ty)| (name, ty, Datum::Null)).collect())
                    } else { Datum::Null };
                    let mut variable = Variable { ty: oid, value };
                    if let Some(query) = initial {
                        variable.assign(self.block_query(&access, query, frame, control)?)?;
                        if !typed_row { variable.bind()?; }
                    }
                    if frame.variables.insert(name.clone(), variable).is_some() {
                        return Err(sql_error::syntax());
                    }
                }
                BlockStatement::RowCount(name) => {
                    let target = frame.variables.get_mut(name).ok_or_else(sql_error::syntax)?;
                    target.assign(Datum::Text(frame.row_count.to_string()))?;
                    target.bind()?;
                }
                BlockStatement::Perform(query) => {
                    let rows = self.read_block_rows(&access, query, false, control, frame)?;
                    frame.row_count = rows.rows.len() as u64;
                    frame.set_found(frame.row_count > 0);
                }
                BlockStatement::Write { query: source, into } => {
                    let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                    let (parsed, types, parameters) = self.bind_block_sql(resolver, source, &frame.variables)?;
                    let crate::Statement::Write(write) = parsed.classify()? else {
                        return Err(sql_error::unsupported());
                    };
                    let mode = if types.is_empty() { Parameters::Simple } else { Parameters::Prepared(&types) };
                    let (count, returned) = self.block_write(&access, control, pending, write, (mode, &parameters))?;
                    frame.row_count = count;
                    frame.set_found(count > 0);
                    if let Some((columns, rows)) = returned {
                        if into.is_empty() { return Err(sql_error::syntax()); }
                        if rows.len() > 1 {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::TOO_MANY_ROWS,
                                "query returned more than one row").into());
                        }
                        let columns = columns.into_iter().map(|c| {
                            Ok((std::str::from_utf8(&c.name)?.to_owned(), c.descriptor.sql_type))
                        }).collect::<error::Result<Vec<_>>>()?;
                        let mut output = BlockRows { columns, rows: rows.into_iter() };
                        let values = output.rows.next();
                        let value = output.record(resolver, values)?;
                        assign_into(resolver, &mut frame.variables, into, value)?;
                    } else if !into.is_empty() {
                        return Err(sql_error::syntax());
                    }
                }
                BlockStatement::ExecuteInto { query, name } => {
                    let Datum::Text(sql) = self.block_query(&access, query, frame, control)? else {
                        return Err(sql_error::unsupported());
                    };
                    let value = self.block_query(&access, sql.as_bytes(), &BlockFrame::default(), control)?;
                    frame.variables.get_mut(name).ok_or_else(sql_error::syntax)?.assign(value)?;
                }
                BlockStatement::Noop => {}
                BlockStatement::IntegerLoop { name, first, last, body } => {
                    let shadowed = frame.variables.remove(name);
                    stack.push(Step::IntegerLoop(name, *first..=*last, body, shadowed));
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
                BlockStatement::ForQuery { names, query, body } => {
                    for name in names {
                        let target = frame.variables.get(name).ok_or_else(sql_error::syntax)?;
                        if names.len() > 1 && target.accepts_row() { return Err(sql_error::syntax()); }
                    }
                    let rows = self.read_block_rows(&access, query, false, control, frame)?;
                    if rows.rows.len() == 0 {
                        frame.set_found(false);
                        assign_into(resolver, &mut frame.variables, names, rows.record(resolver, None)?)?;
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
                BlockStatement::SelectInto { names, query } => {
                    let mut rows = self.read_block_rows(&access, query, true, control, frame)?;
                    let first = rows.rows.next();
                    frame.row_count = u64::from(first.is_some());
                    frame.set_found(first.is_some());
                    let value = rows.record(resolver, first)?;
                    assign_into(resolver, &mut frame.variables, names, value)?;
                }
                BlockStatement::AssignField { name, field, query } => {
                    let value = self.block_query(&access, query, frame, control)?;
                    let variable = frame.variables.get_mut(name).ok_or_else(sql_error::syntax)?;
                    variable.prepare_fields(resolver)?;
                    let Datum::Row(fields) = &mut variable.value else {
                        return Err(sql_error::unsupported());
                    };
                    let (_, ty, target) = fields.iter_mut().find(|(n, _, _)| n == field)
                        .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?;
                    let scalar = match value {
                        Datum::Null => ScalarValue::NULL,
                        Datum::Text(text) => scalar::postgres_input(
                            text, ty.builtin().ok_or_else(sql_error::unsupported)?, ty.typmod(),
                        )?,
                        _ => return Err(sql_error::unsupported()),
                    };
                    *target = Datum::read(resolver, ty.clone(), scalar.clone())?;
                    if matches!(name.as_str(), "old" | "new") && frame.variables.contains_key("tg_op") {
                        frame.changes.entry(name.clone()).or_default().insert(field.clone(), scalar);
                    }
                }
                BlockStatement::Read { name, query } => {
                    let value = self.block_query(&access, query, frame, control)?;
                    frame.variables
                        .get_mut(name)
                        .ok_or_else(sql_error::syntax)?
                        .assign(value)?;
                }
                BlockStatement::Field {
                    name,
                    source,
                    field,
                } => {
                    let value = frame.variables
                        .get(source)
                        .ok_or_else(sql_error::syntax)?
                        .value
                        .fields(resolver)?
                        .into_iter()
                        .find(|(n, _)| n == field)
                        .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?
                        .1
                        .clone();
                    frame.variables
                        .get_mut(name)
                        .ok_or_else(sql_error::syntax)?
                        .assign(value)?;
                }
                BlockStatement::Raise { offset, info, exception, format, arguments, options } => {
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
                                text.push_str(&local.value.display(resolver)?);
                            } else {
                                let query = [b"SELECT ".as_slice(), arg].concat();
                                let value = self.block_query(&access, &query, frame, control)?;
                                text.push_str(&value.display(resolver)?);
                            }
                        }
                    }
                    if args.next().is_some() {
                        return Err(sql_error::syntax());
                    }
                    let mut state = None;
                    let mut constraint = None;
                    for (key, expr) in options {
                        let Datum::Text(value) = self.block_query(&access, expr, frame, control)? else {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                                "RAISE statement option cannot be null").into());
                        };
                        match key.as_str() {
                            "errcode" if state.is_none() => state = Some(exception_state(&value)?),
                            "constraint" if constraint.is_none() => constraint = Some(value),
                            _ => return Err(sql_error::syntax()),
                        }
                    }
                    if *exception {
                        let mut report = sql_error::Diagnostic::error(
                            state.unwrap_or(sql_error::SqlState::RAISE_EXCEPTION), text);
                        report.constraint = constraint;
                        if let Some((function, lines)) = &frame.function {
                            let line = 1 + lines.partition_point(|n| n < offset);
                            report.context = Some(format!("PL/pgSQL function {function} line {line} at RAISE"));
                        }
                        return Err(report.into());
                    }
                    let state = state.unwrap_or(sql_error::SqlState::SUCCESSFUL_COMPLETION);
                    if *info {
                        notices.0.push(super::super::Notice::new("INFO", state, text));
                    } else {
                        notices.push((state, text));
                    }
                }
                BlockStatement::ReturnVoid => return Ok(Some(Datum::Void)),
                BlockStatement::ReturnRow { old } => {
                    let name = if *old { "old" } else { "new" };
                    let value = frame.variables.get(name).ok_or_else(sql_error::syntax)?;
                    return Ok(Some(if frame.variables.contains_key("tg_op") {
                        Datum::ReturnedRow {
                            old: *old, changes: frame.changes.remove(name).unwrap_or_default(),
                        }
                    } else {
                        value.value.clone()
                    }));
                }
                BlockStatement::ReturnQuery(_) => return Err(sql_error::unsupported()),
                BlockStatement::Return(sql) => {
                    return self.block_query(&access, sql, frame, control).map(Some);
                }
                command @ (BlockStatement::Utility(_) | BlockStatement::Execute(_)) => {
                    let dynamic;
                    let sql = match command {
                        BlockStatement::Utility(sql) => sql.as_slice(),
                        BlockStatement::Execute(expr) => {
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
                    let parsed = parse(sql, self.compile_settings())?;
                    frame.row_count = match parsed.classify()? {
                        crate::Statement::Ddl(command @ (super::DdlStatement::Privileges(_)
                            | super::DdlStatement::CreateExtension { .. }
                            | super::DdlStatement::DropExtension { .. }
                            | super::DdlStatement::Function(..)
                            | super::DdlStatement::CreateIndex(_))) => {
                            if matches!(&command, super::DdlStatement::CreateIndex(index) if index.concurrently) {
                                return Err(sql_error::Diagnostic::error(
                                    sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                                    "CREATE INDEX CONCURRENTLY cannot be executed from a function",
                                ).into());
                            }
                            let notice = |message| self.function_notice(message);
                            let context = self.ddl_context(tx)?.with_notice(&notice);
                            self.stage_utility(context, command, notices, settings, &mut Default::default())?;
                            0
                        }
                        crate::Statement::Ddl(super::DdlStatement::AlterTable { table, actions }) => {
                            self.alter_table(ddl, table, actions, notices, settings)?;
                            0
                        }
                        crate::Statement::Ddl(super::DdlStatement::Trigger(syntax)) => {
                            super::trigger::execute(self, tx, ddl, resolver, syntax, notices)?;
                            0
                        }
                        crate::Statement::Write(write) => {
                            let pending = frame.checks.as_mut().ok_or_else(sql_error::unsupported)?.get_mut();
                            let (count, _) = self.block_write(&access, control, pending, write, (Parameters::Simple, &[]))?;
                            count
                        }
                        _ => return Err(sql_error::unsupported()),
                    };
                }
            }
        }
        Ok(None)
    }
}
