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

use super::super::compile::Query;
use super::Run;
use super::{
    add_context, annotate, Bindings, Datum, Execution, Expression, Oid, Parameters, Resolver,
    Scope, Session,
};
use crate::rows::{Access, DeferredChecks};
use crate::session::{compile_read, functions::Calls, output_batch_size};
use executor::MemoryLimit;
use sql_error::{Diagnostic, SqlState};
use sql_function::SetContext;
use std::cell::RefCell;
use values::ScalarValue;

pub(in crate::session::ddl::block) struct SetResult<'a> {
    fields: Vec<(String, Oid)>,
    record_projection: Option<Vec<sql_types::SqlType>>,
    rows: &'a mut Vec<Vec<ScalarValue>>,
    reserve: &'a mut dyn FnMut(usize) -> bool,
}

impl Session {
    pub(in crate::session) fn block_rows(
        &self,
        access: &Access<'_>,
        oid: Oid,
        types: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        set: SetContext<'_>,
        pending: Option<&mut DeferredChecks>,
        settings: &crate::session::functions::AttemptSettings,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        let mut rows = Vec::new();
        self.invoke_block(
            access,
            oid,
            types,
            args,
            pending,
            Some((set, &mut rows)),
            settings,
        )?;
        Ok(rows)
    }
}

impl<'a> SetResult<'a> {
    pub(in crate::session::ddl::block) fn new(
        context: &'a mut SetContext<'_>,
        rows: &'a mut Vec<Vec<ScalarValue>>,
        resolver: Resolver<'_, '_>,
        result: &sql_types::SqlType,
        outputs: &[(String, Oid)],
    ) -> error::Result<Self> {
        let fields = if !context.fields.is_empty() {
            context.fields.to_vec()
        } else if !outputs.is_empty() {
            outputs.to_vec()
        } else if result.oid() == Oid::RECORD {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "record type has not been registered",
            )
            .into());
        } else if result.is_composite() {
            resolver
                .composite_fields(result.oid())?
                .into_iter()
                .map(|(name, ty)| (name, ty.oid()))
                .collect()
        } else {
            vec![(String::new(), result.oid())]
        };
        let record_projection = if context.fields.is_empty()
            && (result.oid() == Oid::RECORD || result.is_composite())
        {
            Some(
                fields
                    .iter()
                    .map(|(_, ty)| resolver.resolve_type(*ty, -1, Oid::INVALID))
                    .collect::<Result<_, _>>()?,
            )
        } else {
            None
        };
        Ok(Self {
            fields,
            record_projection,
            rows,
            reserve: &mut *context.reserve,
        })
    }

    pub(in crate::session::ddl::block) fn append(
        &mut self,
        row: Vec<ScalarValue>,
    ) -> error::Result<()> {
        if row.len() != self.fields.len() {
            return Err(sql_error::invalid_row());
        }
        let row = if let Some(types) = &self.record_projection {
            vec![scalar::record::construct(row, types)?]
        } else {
            row
        };
        let bytes = row.iter().fold(
            row.capacity()
                .saturating_mul(std::mem::size_of::<ScalarValue>()),
            |n, value| n.saturating_add(value.retained_payload_bytes()),
        );
        let extra = if self.rows.len() == self.rows.capacity() {
            self.rows.capacity().max(4)
        } else {
            0
        };
        if !(self.reserve)(bytes.saturating_add(extra.saturating_mul(std::mem::size_of_val(&row))))
        {
            return Err(MemoryLimit.into());
        }
        if extra > 0 {
            self.rows
                .try_reserve_exact(extra)
                .map_err(|_| MemoryLimit)?;
        }
        self.rows.push(row);
        Ok(())
    }

    pub(in crate::session::ddl::block) fn append_record(
        &mut self,
        resolver: Resolver<'_, '_>,
        value: Datum,
        message: &'static str,
    ) -> error::Result<()> {
        let row = match value {
            Datum::Null => vec![ScalarValue::NULL; self.fields.len()],
            Datum::Row(_, fields) => {
                self.check(resolver, fields.iter().map(|f| f.ty.oid()), message)?;
                fields
                    .into_iter()
                    .map(|f| f.value.return_value(resolver, f.ty.oid()))
                    .collect::<error::Result<Vec<_>>>()?
            }
            Datum::Named(oid, fields) => {
                let layout = resolver.composite_slots(oid)?;
                let live = layout
                    .into_iter()
                    .zip(fields)
                    .filter_map(|(column, value)| column.map(|(_, ty)| (ty.oid(), value)))
                    .collect::<Vec<_>>();
                self.check(resolver, live.iter().map(|(oid, _)| *oid), message)?;
                live.into_iter()
                    .map(|(oid, v)| v.return_value(resolver, oid))
                    .collect::<error::Result<Vec<_>>>()?
            }
            Datum::Scalar(..) => {
                return Err(Diagnostic::error(
                    SqlState::DATATYPE_MISMATCH,
                    "cannot return non-composite value from function returning composite type",
                )
                .into());
            }
        };
        self.append(row)
    }

    fn check(
        &self,
        resolver: Resolver<'_, '_>,
        actual: impl ExactSizeIterator<Item = Oid>,
        message: &'static str,
    ) -> error::Result<()> {
        let count = actual.len();
        for (i, (ty, (name, target))) in actual.zip(&self.fields).enumerate() {
            if ty != *target {
                let mut error = Diagnostic::error(SqlState::DATATYPE_MISMATCH, message);
                let column = format!(r#"column "{name}" (position {})"#, i + 1);
                error.detail = Some(format!(
                    "Returned type {} does not match expected type {} in {column}.",
                    resolver.format_type(ty, None)?,
                    resolver.format_type(*target, None)?
                ));
                return Err(error.into());
            }
        }
        if count != self.fields.len() {
            let mut error = Diagnostic::error(SqlState::DATATYPE_MISMATCH, message);
            error.detail = Some(format!(
                "Number of returned columns ({count}) does not match expected column count ({}).",
                self.fields.len()
            ));
            return Err(error.into());
        }
        Ok(())
    }
}

impl Execution<'_, '_> {
    pub(super) fn return_next(
        &mut self,
        expr: Option<&Expression>,
        scope: Scope,
        run: Run<'_>,
    ) -> error::Result<()> {
        let result = &self.frame.program.result;
        let row = if let Some(expr) = expr {
            let value = self.evaluate(expr, scope, run)?;
            if let (Datum::Null, Some((slot, None))) = (&value, &expr.variable) {
                let namespace = &self.frame.program.namespace;
                if namespace.types[*slot] == Oid::RECORD {
                    let name = namespace
                        .parameter_name(*slot)
                        .ok_or_else(sql_error::invalid_row)?;
                    return Err(super::unassigned_record(name));
                }
            }
            let env = self.environment();
            let access = env.access()?;
            let resolver = access.resolver()?;
            if !result.is_composite() && result.oid() != Oid::RECORD {
                vec![value.assignment(self.session, &access, result.oid())?.scalar()?]
            } else {
                let message = if matches!(expr.variable, Some((_, None))) {
                    "wrong record type supplied in RETURN NEXT"
                } else {
                    "returned record type does not match expected record type"
                };
                let set = self.frame.set.as_mut().ok_or_else(sql_error::invalid_row)?;
                return set.append_record(resolver, value, message);
            }
        } else {
            self.frame
                .program
                .outputs
                .iter()
                .map(|&slot| self.frame.slots[slot].scalar())
                .collect::<error::Result<Vec<_>>>()?
        };
        self.frame
            .set
            .as_mut()
            .ok_or_else(sql_error::invalid_row)?
            .append(row)
    }

    pub(super) fn return_query(
        &mut self,
        query: &Query,
        scope: Scope,
        run: Run<'_>,
    ) -> error::Result<()> {
        let sql;
        let (source, bindings) = match query {
            Query::Static(source) => (source.as_slice(), Bindings::Locals(&self.frame, scope)),
            Query::Dynamic { query, using } => {
                let (command, parameters) = self.dynamic_query(query, using, scope, run)?;
                sql = command;
                (sql.as_bytes(), Bindings::Using(parameters))
            }
        };
        let env = self.environment();
        let access = env.access()?;
        let prepared = self.session.bind_block_sql(&access, source, bindings).and_then(
            |(parsed, types, parameters)| {
                let mode = if types.is_empty() {
                    Parameters::Simple
                } else {
                    Parameters::Prepared(&types)
                };
                match parsed.classify()? {
                    crate::Statement::Select {
                        query,
                        explain: None,
                    } => {
                        let plan =
                            compile_read(&access, query, mode).map_err(|err| parsed.locate(err))?;
                        Ok((plan, parameters))
                    }
                    crate::Statement::Ddl(crate::DdlStatement::CreateAs { .. }) => {
                        Err(Diagnostic::error(
                            SqlState::SYNTAX_ERROR,
                            "SELECT INTO query does not return tuples",
                        )
                        .into())
                    }
                    _ => Err(sql_error::unsupported()),
                }
            },
        );
        let (plan, parameters) = prepared.map_err(|error| sql_context(error, source))?;
        let set = self.frame.set.as_mut().ok_or_else(sql_error::invalid_row)?;
        set.check(
            access.resolver()?,
            plan.columns().iter().map(|c| c.descriptor.sql_type.oid()),
            "structure of query does not match function result type",
        )
        .map_err(|error| sql_context(error, source))?;
        let start = set.rows.len();
        let limit = output_batch_size(&plan, &access)?;
        let checks = RefCell::default();
        let mut calls = Calls::new(self.session, &access).with_settings(run.settings);
        if self.pending.is_some() {
            calls = calls.with_checks(&checks);
        }
        calls
            .evaluate(|eval| {
                plan.execute(&parameters, &access, run.control, eval, |mut batches| {
                    while let Some(batch) = batches.next_batch(limit)? {
                        run.control.check()?;
                        for row in batch {
                            set.append(row)?;
                        }
                    }
                    Ok(())
                })
            })
            .map_err(|error| sql_context(error, source))?;
        if let Some(pending) = self.pending.as_deref_mut() {
            pending.append(checks.into_inner());
        }
        let count = set.rows.len() - start;
        self.frame.processed(count as u64);
        Ok(())
    }
}

fn sql_context(error: error::Error, source: &[u8]) -> error::Error {
    annotate(error, |report| {
        let sql = String::from_utf8_lossy(source);
        if let Some(position) = report.position.take() {
            report.internal_query = Some((sql.into_owned(), position));
        } else {
            add_context(report, format!(r#"SQL statement "{sql}""#));
        }
    })
}
