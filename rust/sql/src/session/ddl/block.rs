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
use row_data::{record, Value};
use sql_types::postgres::{Builtin, TypeRef};
use std::{collections::BTreeMap, num::NonZeroUsize};

#[derive(Clone)]
enum Datum {
    Null,
    Text(String),
    Named(Oid, Vec<Datum>),
    Row(Vec<(String, Datum)>),
}

impl Datum {
    fn read(resolver: Resolver<'_, '_>, ty: TypeRef, value: Value) -> error::Result<Self> {
        if matches!(value, Value::Null) {
            return Ok(Self::Null);
        }
        let text = scalar::postgres_text(&value, ty.builtin().unwrap_or(Builtin::Text))?;
        Self::decode(resolver, ty, text, 0)
    }

    fn decode(
        resolver: Resolver<'_, '_>,
        ty: TypeRef,
        text: String,
        depth: usize,
    ) -> error::Result<Self> {
        if ty.builtin().is_some() {
            return Ok(Self::Text(text));
        }
        if depth >= 64 {
            return Err(sql_error::unsupported());
        }
        let layout = resolver.composite_slots(ty.oid)?;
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
        Ok(Self::Named(ty.oid, fields))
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
    fn bind(&self) -> error::Result<(TypeRef, Value)> {
        let ty = Builtin::from_oid(self.ty).ok_or_else(sql_error::unsupported)?;
        let value = match &self.value {
            Datum::Null => Value::Null,
            Datum::Text(text) => scalar::postgres_input(text.clone(), ty, -1)?,
            _ => return Err(sql_error::unsupported()),
        };
        Ok((ty.type_ref(), value))
    }

    fn assign(&mut self, value: Datum) -> error::Result<()> {
        let valid = match &value {
            Datum::Null => true,
            Datum::Row(_) => self.ty == Builtin::Record.oid(),
            Datum::Named(oid, _) => self.ty == *oid || self.ty == Builtin::Record.oid(),
            Datum::Text(_) => Builtin::from_oid(self.ty).is_some_and(|ty| !ty.pseudo()),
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

impl Session {
    fn block_query(
        &self,
        access: &Access<'_>,
        source: &[u8],
        into: bool,
        variables: &BTreeMap<String, Variable>,
    ) -> error::Result<Datum> {
        let mut parsed = parse(source, self.compile_settings())?;
        let names = variables
            .iter()
            .filter(|(_, var)| Builtin::from_oid(var.ty).is_some_and(|ty| !ty.pseudo()))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        let mut parameters = Vec::new();
        let mut types = Vec::new();
        for index in parsed.bind_locals(&names)? {
            let (ty, value) = variables[&names[index]].bind()?;
            types.push(Some(ty));
            parameters.push(value);
        }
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
            let ty = column.logical_type.ok_or_else(sql_error::unsupported)?;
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
        args: &[Value],
    ) -> error::Result<Value> {
        let owner = access.owner.ok_or_else(sql_error::unsupported)?;
        if owner.is_read_only() {
            return Err(super::TxFailure::ReadOnly.into());
        }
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
        if def.args.len() != args.len() {
            return Err(sql_error::invalid_row());
        }
        let mut variables = BTreeMap::new();
        for (i, (ty, value)) in def.args.iter().zip(args).enumerate() {
            let Some(name) = names.get(i).filter(|s| !s.is_empty()) else {
                continue;
            };
            variables.insert(
                name.clone(),
                Variable {
                    ty: ty.oid,
                    value: Datum::read(resolver, *ty, value.clone())?,
                },
            );
        }
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(owner)?.with_notice(&notice);
        let mut notices = Notices::default();
        self.block_depth.set(depth + 1);
        let result =
            self.interpret_block(&ddl, source.as_bytes(), &mut notices, &mut None, variables);
        self.block_depth.set(depth);
        self.notices.borrow_mut().extend(notices.0);
        let mut output = Variable {
            ty: def.result.oid,
            value: Datum::Null,
        };
        output.assign(result?.ok_or_else(sql_error::unsupported)?)?;
        Ok(output.bind()?.1)
    }

    pub(super) fn run_block(
        &self,
        ddl: &Ddl<'_>,
        source: &[u8],
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<()> {
        if self
            .interpret_block(ddl, source, notices, settings, BTreeMap::new())?
            .is_some()
        {
            return Err(sql_error::syntax());
        }
        Ok(())
    }

    fn interpret_block(
        &self,
        ddl: &Ddl<'_>,
        source: &[u8],
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
        mut variables: BTreeMap<String, Variable>,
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
