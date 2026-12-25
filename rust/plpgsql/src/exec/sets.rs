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

use super::{add_context, annotate, Bindings, Datum, Execution, Expression, Oid, Resolver, Scope};
use sql_error::{Diagnostic, SqlState};
use sql_spi::{Host, Purpose, Set as SetContext};
use values::ScalarValue;

fn memory_limit() -> Diagnostic {
    Diagnostic::error(SqlState::OUT_OF_MEMORY, "query memory limit exceeded")
}

pub(crate) struct SetResult<'a> {
    resolver: Resolver<'a>,
    fields: Vec<(String, Oid)>,
    pub(super) layouts: sql_spi::RecordLayouts,
    record_projection: Option<Vec<sql_types::SqlType>>,
    rows: &'a mut Vec<Vec<ScalarValue>>,
    reserve: &'a mut dyn FnMut(usize) -> bool,
}

impl<'a> SetResult<'a> {
    pub(crate) fn new(
        context: &'a mut SetContext<'_>,
        rows: &'a mut Vec<Vec<ScalarValue>>,
        resolver: Resolver<'a>,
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
            layouts: Default::default(),
            resolver,
            record_projection,
            rows,
            reserve: &mut *context.reserve,
        })
    }

    pub(crate) fn append(&mut self, row: Vec<ScalarValue>) -> error::Result<()> {
        if row.len() != self.fields.len() {
            return Err(sql_error::invalid_row());
        }
        let row = if let Some(types) = &self.record_projection {
            vec![self.resolver.record(row, types)?]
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
            return Err(memory_limit().into());
        }
        if extra > 0 {
            self.rows
                .try_reserve_exact(extra)
                .map_err(|_| memory_limit())?;
        }
        self.rows.push(row);
        Ok(())
    }

    pub(crate) fn append_record(
        &mut self,
        resolver: Resolver<'_>,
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
            Datum::Named(oid, fields, prior) => {
                let layout = resolver.composite_slots(oid)?;
                sql_spi::RecordLayouts::check(&prior, &layout)?;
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
            Datum::Scalar(..) | Datum::Container(..) => {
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
        resolver: Resolver<'_>,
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

impl Execution<'_> {
    pub(super) fn return_next(
        &mut self,
        expr: Option<&Expression>,
        scope: Scope,
    ) -> error::Result<()> {
        let result = &self.frame.program.result;
        let row = if let Some(expr) = expr {
            let value = self.evaluate(expr, scope)?;
            if let (Datum::Null, Some((slot, None))) = (&value, &expr.variable) {
                let namespace = &self.frame.program.namespace;
                if namespace.types[*slot] == Oid::RECORD {
                    let name = namespace
                        .parameter_name(*slot)
                        .ok_or_else(sql_error::invalid_row)?;
                    return Err(super::unassigned_record(name));
                }
            }

            let resolver = self.host.types();
            if !result.is_composite() && result.oid() != Oid::RECORD {
                vec![value.assignment(self.host, result.oid())?.scalar()?]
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
            let set = self.frame.set.as_mut().ok_or_else(sql_error::invalid_row)?;
            self.frame
                .program
                .outputs
                .iter()
                .map(|&slot| {
                    self.frame.slots[slot].materialize(self.host.types(), &mut set.layouts)
                })
                .collect::<error::Result<Vec<_>>>()?
        };
        self.frame
            .set
            .as_mut()
            .ok_or_else(sql_error::invalid_row)?
            .append(row)
    }

    pub(super) fn return_query(&mut self, query: &Query, scope: Scope) -> error::Result<()> {
        let sql;
        let (source, bindings) = match query {
            Query::Static(source) => (source.as_slice(), Bindings::Locals(&self.frame, scope)),
            Query::Dynamic { query, using } => {
                let (command, parameters) = self.dynamic_query(query, using, scope)?;
                sql = command;
                (sql.as_bytes(), Bindings::Using(parameters))
            }
        };

        let plan = bindings
            .bind(self.host, |bind| {
                self.host.prepare(source, bind, Purpose::ReturnQuery)
            })
            .map_err(|e| sql_context(self.host, e, source))?;
        let set = self.frame.set.as_mut().ok_or_else(sql_error::invalid_row)?;
        set.check(
            self.host.types(),
            plan.columns().iter().map(|c| c.1.oid()),
            "structure of query does not match function result type",
        )
        .map_err(|error| sql_context(self.host, error, source))?;
        let start = set.rows.len();
        plan.stream(sql_spi::StreamMode::Collect, &mut |row| {
            set.append(row)?;
            Ok(true)
        })
        .map_err(|e| sql_context(self.host, e, source))?;
        let count = set.rows.len() - start;
        self.frame.processed(count as u64);
        Ok(())
    }
}

fn sql_context(host: &dyn Host, error: error::Error, source: &[u8]) -> error::Error {
    annotate(host, error, |report| {
        let sql = String::from_utf8_lossy(source);
        if let Some(position) = report.position.take() {
            report.internal_query = Some(Box::new(sql_error::InternalQuery { sql: sql.into_owned(), position }));
        } else {
            add_context(report, format!(r#"SQL statement "{sql}""#));
        }
    })
}
