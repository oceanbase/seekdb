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
    Null,
    Text(String),
    Named(Oid, Vec<Datum>),
    Row(Vec<(String, Datum)>),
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
            Self::Row(fields) => Ok(fields.iter().map(|(n, v)| (n.clone(), v)).collect()),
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
            Self::Null => Ok("<NULL>".into()),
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

struct Variable {
    ty: Oid,
    value: Datum,
}

impl Variable {
    fn bind(&self) -> error::Result<(SqlType, ScalarValue)> {
        let ty = Oid::as_builtin(self.ty).ok_or_else(sql_error::unsupported)?;
        let value = match &self.value {
            Datum::Null => ScalarValue::NULL,
            Datum::Text(text) => scalar::postgres_input(text.clone(), ty, -1)?,
            _ => return Err(sql_error::unsupported()),
        };
        Ok((ty.sql_type(), value))
    }

    fn assign(&mut self, value: Datum) -> error::Result<()> {
        let valid = match &value {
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

fn block_parameters(
    resolver: Resolver<'_, '_>, names: &[String], types: &[SqlType], args: &[ScalarValue],
) -> error::Result<BTreeMap<String, Variable>> {
    if types.len() != args.len() {
        return Err(sql_error::invalid_row());
    }
    let mut variables = BTreeMap::new();
    for (i, (ty, value)) in types.iter().zip(args).enumerate() {
        let Some(name) = names.get(i).filter(|s| !s.is_empty()) else {
            continue;
        };
        variables.insert(
            name.clone(),
            Variable {
                ty: ty.oid(),
                value: Datum::read(resolver, ty.clone(), value.clone())?,
            },
        );
    }
    Ok(variables)
}

impl Session {
    fn bind_block_sql<'a>(
        &self, source: &'a [u8], variables: &BTreeMap<String, Variable>,
    ) -> error::Result<(crate::ParsedStatement<'a>, Vec<Option<SqlType>>, Vec<ScalarValue>)> {
        let mut parsed = parse(source, self.compile_settings())?;
        let names = variables
            .iter()
            .filter(|(_, var)| Oid::as_builtin(var.ty).is_some_and(|ty| !ty.pseudo()))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        let mut parameters = Vec::new();
        let mut types = Vec::new();
        for index in parsed.bind_locals(&names)? {
            let (ty, value) = variables[&names[index]].bind()?;
            types.push(Some(ty));
            parameters.push(value);
        }
        Ok((parsed, types, parameters))
    }

    fn block_query(
        &self,
        access: &Access<'_>,
        source: &[u8],
        into: bool,
        variables: &BTreeMap<String, Variable>,
    ) -> error::Result<Datum> {
        let (parsed, types, parameters) = self.bind_block_sql(source, variables)?;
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
        let plan = compile_read(access, query, mode).map_err(|err| parsed.locate(err))?;
        let mut result = None;
        let functions = functions::Calls::new(self, access);
        functions.evaluate(|eval| {
            plan.execute(
                &parameters,
                access,
                executor::ExecContext::default(),
                eval,
                |mut batches| {
                    if result.is_none() {
                        result = batches
                            .next_batch(NonZeroUsize::MIN)?
                            .and_then(|batch| batch.into_iter().next());
                    }
                    Ok(())
                },
            )
        })?;
        let Some(values) = result else {
            return Ok(Datum::Null);
        };
        let mut fields = Vec::new();
        for (column, value) in plan.columns().iter().zip(values) {
            let ty = column.descriptor.sql_type.clone();
            fields.push((
                std::str::from_utf8(&column.name)?.into(),
                Datum::read(access.resolver()?, ty, value)?,
            ));
        }
        if into {
            return Ok(Datum::Row(fields));
        }
        if let [(_, value)] = fields.as_mut_slice() {
            return Ok(std::mem::replace(value, Datum::Null));
        }
        Err(sql_error::unsupported())
    }

    pub(in crate::session) fn call_block(
        &self,
        access: &Access<'_>,
        oid: Oid,
        args: &[ScalarValue],
        pending: Option<&mut crate::rows::DeferredChecks>,
    ) -> error::Result<ScalarValue> {
        let depth = self.block_depth.get();
        if depth >= 16 {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                "stack depth limit exceeded",
            )
            .into());
        }
        let resolver = access.resolver()?;
        let (source, names, def) = resolver.session_function(oid)?;
        if matches!(def.body, query::FunctionBody::Query { .. }) {
            let plan = self.routine_query(access, source.as_bytes(), &def.name, &names, &def.args,
                def.result.oid(), &def.outputs)?;
            let mut rows = self.execute_routine_query(access, plan, args, false)?;
            let row = rows.pop().ok_or_else(sql_error::invalid_row)?;
            let types = def.outputs.iter().map(|(_, ty)| ty.sql_type()).collect::<Vec<_>>();
            return Ok(scalar::record::construct(row, &types)?);
        }
        let owner = access.owner.ok_or_else(sql_error::unsupported)?;
        if owner.is_read_only() {
            return Err(super::TxFailure::ReadOnly.into());
        }
        let variables = block_parameters(resolver, &names, &def.args, args)?;
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(owner)?.with_notice(&notice);
        let mut notices = Notices::default();
        self.block_depth.set(depth + 1);
        let result =
            self.interpret_block(&ddl, source.as_bytes(), &mut notices, &mut None, variables, pending);
        self.block_depth.set(depth);
        self.notices.borrow_mut().extend(notices.0);
        if def.result.oid() == Oid::VOID {
            if result?.is_some() {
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn routine_query(
        &self, access: &Access<'_>, source: &[u8], name: &str, names: &[String],
        types: &[SqlType], result: Oid, outputs: &[(String, Oid)],
    ) -> error::Result<crate::session::ReadPlan> {
        let parsed = parse(source, self.compile_settings())?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let plan = compile_read(access, query, Parameters::Routine { name, names, types })
            .map_err(|err| parsed.locate(err))?;
        let actual = plan.columns().iter().map(|col| col.descriptor.sql_type.oid());
        let mismatch = if outputs.is_empty() {
            actual.ne([result])
        } else {
            actual.ne(outputs.iter().map(|(_, ty)| *ty))
        };
        if mismatch {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_FUNCTION_DEFINITION,
                format!("return type mismatch in function declared to return {}",
                    access.resolver()?.format_type(result, None)?)).into());
        }
        Ok(plan)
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
        let (source, names, def) = resolver.session_function(oid)?;
        if matches!(def.body, query::FunctionBody::Query { .. }) {
            let plan = self.routine_query(access, source.as_bytes(), &def.name, &names, &def.args,
                def.result.oid(), &def.outputs)?;
            return self.execute_routine_query(access, plan, args, def.returns_set);
        }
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
        let (parsed, types, parameters) = self.bind_block_sql(sql, &variables)?;
        let crate::Statement::Select { query, explain: None } = parsed.classify()? else {
            return Err(sql_error::unsupported());
        };
        let mode = if types.is_empty() { Parameters::Simple } else { Parameters::Prepared(&types) };
        let plan = compile_read(access, query, mode)?;
        if plan.columns().iter().map(|c| c.descriptor.sql_type.oid()).ne(outputs.iter().map(|(_, t)| *t)) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                "structure of query does not match function result type").into());
        }
        self.execute_routine_query(access, plan, &parameters, true)
    }

    fn execute_routine_query(
        &self, access: &Access<'_>, plan: crate::session::ReadPlan, parameters: &[ScalarValue], set: bool,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let depth = self.block_depth.get();
        let mut rows = Vec::new();
        self.block_depth.set(depth + 1);
        let result = functions::Calls::new(self, access).evaluate(|eval| {
            plan.execute(parameters, access, executor::ExecContext::default(), eval, |mut batches| {
                let size = if set { NonZeroUsize::new(64).unwrap() } else { NonZeroUsize::MIN };
                while let Some(batch) = batches.next_batch(size)? {
                    rows.extend(batch);
                    if !set && !rows.is_empty() { break; }
                }
                if !set && rows.is_empty() {
                    rows.push(vec![ScalarValue::NULL; plan.columns().len()]);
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
    ) -> error::Result<()> {
        if self
            .interpret_block(ddl, source, notices, settings, BTreeMap::new(), None)?
            .is_some()
        {
            return Err(sql_error::syntax());
        }
        Ok(())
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
            variables, Some(pending));
        self.notices.borrow_mut().extend(notices.0);
        match result? {
            Some(Datum::Null) => Ok(()),
            _ => Err(sql_error::unsupported()),
        }
    }

    fn interpret_block(
        &self,
        ddl: &Ddl<'_>,
        source: &[u8],
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
        mut variables: BTreeMap<String, Variable>,
        mut pending: Option<&mut crate::rows::DeferredChecks>,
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
        let tx = ddl.storage().transaction();
        for statement in program {
            let access = Access {
                path: self.search_path(),
                settings: Some((self.config.as_ref(), &self.settings)),
                bindings: Default::default(),
                owner: Some(tx),
                reads: None,
                instance: &self.instance,
                snapshot: self.instance.engine().catalog_snapshot(tx)?,
            };
            let resolver = access.resolver()?;
            match statement {
                BlockStatement::Declare { name, schema, ty } => {
                    let oid = resolver.type_oid(schema.as_deref(), &ty)?.ok_or_else(|| {
                        sql_error::Diagnostic::error(
                            sql_error::SqlState::UNDEFINED_OBJECT,
                            format!("type \"{ty}\" does not exist"),
                        )
                    })?;
                    if variables
                        .insert(
                            name,
                            Variable {
                                ty: oid,
                                value: Datum::Null,
                            },
                        )
                        .is_some()
                    {
                        return Err(sql_error::syntax());
                    }
                }
                BlockStatement::Write(source) => {
                    let pending = pending.as_deref_mut().ok_or_else(sql_error::unsupported)?;
                    let (parsed, types, parameters) = self.bind_block_sql(&source, &variables)?;
                    let crate::Statement::Write(write) = parsed.classify()? else {
                        return Err(sql_error::unsupported());
                    };
                    let mode = if types.is_empty() { Parameters::Simple } else { Parameters::Prepared(&types) };
                    self.block_write(&access, pending, write, (mode, &parameters))?;
                }
                BlockStatement::ExecuteInto { query, name } => {
                    let Datum::Text(sql) = self.block_query(&access, &query, false, &variables)? else {
                        return Err(sql_error::unsupported());
                    };
                    let value = self.block_query(&access, sql.as_bytes(), false, &BTreeMap::new())?;
                    variables.get_mut(&name).ok_or_else(sql_error::syntax)?.assign(value)?;
                }
                BlockStatement::Read { name, query, into } => {
                    let value = self.block_query(&access, &query, into, &variables)?;
                    variables
                        .get_mut(&name)
                        .ok_or_else(sql_error::syntax)?
                        .assign(value)?;
                }
                BlockStatement::Field {
                    name,
                    source,
                    field,
                } => {
                    let value = variables
                        .get(&source)
                        .ok_or_else(sql_error::syntax)?
                        .value
                        .fields(resolver)?
                        .into_iter()
                        .find(|(n, _)| n == &field)
                        .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?
                        .1
                        .clone();
                    variables
                        .get_mut(&name)
                        .ok_or_else(sql_error::syntax)?
                        .assign(value)?;
                }
                BlockStatement::Notice { format, arguments } => {
                    let mut chars = std::str::from_utf8(&format)?.chars().peekable();
                    let mut args = arguments.into_iter();
                    let mut text = String::new();
                    while let Some(c) = chars.next() {
                        if c != '%' {
                            text.push(c);
                        } else if chars.next_if_eq(&'%').is_some() {
                            text.push('%');
                        } else {
                            let arg = args.next().ok_or_else(sql_error::syntax)?;
                            text.push_str(
                                &variables
                                    .get(&arg)
                                    .ok_or_else(sql_error::syntax)?
                                    .value
                                    .display(resolver)?,
                            );
                        }
                    }
                    if args.next().is_some() {
                        return Err(sql_error::syntax());
                    }
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, text));
                }
                BlockStatement::ReturnQuery(_) => return Err(sql_error::unsupported()),
                BlockStatement::Return(sql) => {
                    return self.block_query(&access, &sql, false, &variables).map(Some);
                }
                command @ (BlockStatement::Utility(_) | BlockStatement::Execute(_)) => {
                    let sql = match &command {
                        BlockStatement::Utility(sql) => sql.as_slice(),
                        BlockStatement::Execute(name) => {
                            match &variables.get(name).ok_or_else(sql_error::syntax)?.value {
                                Datum::Text(sql) => sql.as_bytes(),
                                _ => return Err(sql_error::unsupported()),
                            }
                        }
                        _ => unreachable!(),
                    };
                    let parsed = parse(sql, self.compile_settings())?;
                    let crate::Statement::Ddl(super::DdlStatement::AlterTable { table, actions }) =
                        parsed.classify()?
                    else {
                        return Err(sql_error::unsupported());
                    };
                    self.alter_table(ddl, table, actions, notices, settings)?;
                }
            }
        }
        Ok(None)
    }
}
