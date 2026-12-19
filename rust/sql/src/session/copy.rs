// Copyright (c) 2025 OceanBase.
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

mod csv;
mod text;

use super::{Reply, Session, TransactionCommand, trigger::Target, write::ViewRows};
use crate::write::{ModifyTarget, ViewCommand};
use catalog::{Relation, TriggerEvent};
use catalog_types::ColumnVisibility;
use executor::plan::write::WriteOperation;
use parser::{CopyDirection, CopySyntax};
use query::{Assignment, AssignmentValue, BoundParameter, BoundWrite, CatalogColumnId, Expr};
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType};
use std::io::{BufRead, Seek, Write};

struct Field {
    slot: usize,
    ty: Oid,
    logical: SqlType,
}

/// The session holds the relation lock from the protocol handshake until
/// completion. A replayable input lets the normal statement retry loop handle
/// row conflicts without asking the client to retransmit.
pub struct CopyRequest {
    table: ModifyTarget<Relation>,
    fields: Vec<Field>,
    json: bool,
    predicate: Option<std::sync::Arc<scalar::PhysicalExpr>>,
    csv: bool,
    header: bool,
    details: crate::diagnostic::RowDetails,
    insert: Option<WriteOperation>,
    path: Option<String>,
    implicit: bool,
}

impl CopyRequest {
    pub fn column_count(&self) -> usize {
        self.fields.len()
    }
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }
    pub fn is_input(&self) -> bool {
        self.insert.is_some()
    }

    fn consume<W: executor::StatementWriter<Error = error::Error>>(
        &self, resolver: catalog::Resolver<'_, '_>, source: &mut impl BufRead, writer: &mut W, target: &W::Storage,
        eval: scalar::EvalContext<'_>, control: executor::ExecContext<'_>,
    ) -> error::Result<u64> {
        let Some(WriteOperation::Insert { rows, .. }) = &self.insert else {
            return Err(sql_error::invalid_row());
        };
        let mut count = 0;
        text::read_rows(self, resolver, source, |values| {
            let (_, written) = executor::execute_insert(rows, values, writer, target, eval, control,
                |writer, row| {
                    if let Some(predicate) = &self.predicate {
                        let test = predicate.evaluate_with_values(row, &[], eval)?;
                        if test.as_i64().map_err(scalar::Error::from)? != Some(1) {
                            return Ok(false);
                        }
                    }
                    let applied = writer.insert(target, row, false)?;
                    // PostgreSQL COPY counts each tuple dispatched to an
                    // INSTEAD OF chain, even when the chain returns NULL.
                    Ok(applied || matches!(self.table, ModifyTarget::View(_)))
                }).map_err(|e| {
                    let table = self.table.target();
                    crate::diagnostic::with_assignment_columns(e, table.name(), table.columns())
                })?;
            count += written;
            Ok(())
        })?;
        Ok(count)
    }
}

fn fields(schema: &[catalog_types::Column], table: &str, columns: &[parser::Node]) -> error::Result<Vec<Field>> {
    let visible = schema
        .iter()
        .enumerate()
        .filter(|(_, c)| c.visibility == ColumnVisibility::Visible);
    let mut slots = Vec::new();
    if columns.is_empty() {
        slots.extend(visible.filter(|(_, c)| !c.generated).map(|(i, _)| i));
    } else {
        for node in columns {
            let name = std::str::from_utf8(node.as_text())?;
            let (slot, column) = visible
                .clone()
                .find(|(_, c)| c.name == name.as_bytes())
                .ok_or_else(|| {
                    Diagnostic::error(
                        SqlState::UNDEFINED_COLUMN,
                        format!(
                            "column \"{name}\" of relation \"{}\" does not exist",
                            table
                        ),
                    )
                })?;
            if column.generated {
                let mut report = Diagnostic::error(
                    SqlState::GENERATED_ALWAYS,
                    format!("column \"{name}\" is a generated column"),
                );
                report.detail = Some("Generated columns cannot be used in COPY.".into());
                return Err(report.into());
            }
            if slots.contains(&slot) {
                return Err(Diagnostic::error(
                    SqlState::DUPLICATE_COLUMN,
                    format!("column \"{name}\" specified more than once"),
                )
                .into());
            }
            slots.push(slot);
        }
    }
    slots
        .into_iter()
        .map(|slot| {
            let logical = schema[slot].column_type.sql_type.clone();
            let ty = if logical.is_named_enum() {
                logical.oid()
            } else {
                logical.builtin().ok_or_else(sql_error::unsupported)?
            };
            Ok(Field { slot, ty, logical })
        })
        .collect()
}

impl Session {
    pub(super) fn prepare_copy(&mut self, syntax: CopySyntax<'_>) -> error::Result<Reply> {
        self.mode_fixed = true;
        let implicit = self.autocommit() && self.active.is_none();
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(!implicit)?);
        }
        let result = self.bind_copy(syntax, implicit);
        if result.is_err() && implicit {
            self.transaction(TransactionCommand::Rollback)?;
        }
        result.map(|request| Reply::Copy(Box::new(request)))
    }

    fn bind_copy(&self, syntax: CopySyntax<'_>, implicit: bool) -> error::Result<CopyRequest> {
        let access = self.read_access()?;
        let source = crate::TableReference {
            name: syntax.table.table.as_text(),
            schema: syntax.table.schema.map(parser::Node::as_text),
        };
        let (table, fields, columns, rights, details) = match syntax.direction {
            CopyDirection::ToStdout => {
                let (table, reads) = access.copy_source(source)?;
                if table.is_partitioned() {
                    let mut report = Diagnostic::error(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("cannot copy from partitioned table \"{}\"", table.name),
                    );
                    report.hint = Some("Try the COPY (SELECT ...) TO variant.".into());
                    return Err(report.into());
                }
                let fields = fields(table.codec().columns(), &table.name, syntax.columns)?;
                (ModifyTarget::Table(table), fields, None, reads, Default::default())
            }
            _ => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(engine::Transaction::is_read_only)
                {
                    return Err(error::transaction::Failure::ReadOnly.into());
                }
                let write = access.action_target(source, &crate::WriteKind::Insert, ViewCommand::Copy)?;
                // Binding metadata omits the hidden heap locator. COPY
                // assignments need the actual slots of the write executor.
                let stored = match &write.handle {
                    ModifyTarget::Table(binding) => {
                        let table = access.resolve(binding)?;
                        if table.has_row_security() {
                            let mut report = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                                "COPY FROM not supported with row-level security");
                            report.hint = Some("Use INSERT statements instead.".into());
                            return Err(report.into());
                        }
                        Some(table)
                    }
                    ModifyTarget::View(_) => None,
                };
                let schema = stored.as_ref().map_or(write.catalog.columns.as_slice(), |t| t.codec().columns());
                let fields = fields(schema, std::str::from_utf8(source.name)?, syntax.columns)?;
                let details = write.row_details(|| fields.iter().map(|field| write.columns[field.slot].id));
                let table = match write.handle {
                    ModifyTarget::Table(_) => ModifyTarget::Table(stored.ok_or_else(sql_error::invalid_row)?),
                    ModifyTarget::View(view) => ModifyTarget::View(view),
                };
                (table, fields, Some(write.columns), write.access, details)
            }
        };
        let target = table.target();
        let predicate = if let Some(filter) = syntax.filter {
            let name = catalog::TableName { schema: target.schema()?, table: target.name() };
            let metadata = match target {
                Target::Table(t) => t.metadata(),
                Target::View(v) => v.metadata.clone(),
            };
            let bound = self.bind_row_expression(
                name, access.resolver()?, metadata, filter, ::ddl::ExpressionUse::Filter,
            )?;
            let mut slots = Vec::new();
            for column in target.columns() {
                if bound.references_column(CatalogColumnId(column.id)) {
                    if column.generated {
                        let mut report = Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE,
                            "generated columns are not supported in COPY FROM WHERE conditions");
                        report.detail = Some(format!("Column \"{}\" is a generated column.", std::str::from_utf8(&column.name)?));
                        return Err(report.into());
                    }
                    if let Some(access) = &rights {
                        access.require(column.id, sql_types::postgres::acl::Privileges::SELECT)?;
                    }
                }
                slots.push(column.id);
            }
            Some(codegen::row_expression(&bound, &slots)?)
        } else { None };
        if let Some(rights) = rights {
            use sql_types::postgres::acl::Privileges;
            let required = if columns.is_some() { Privileges::INSERT } else { Privileges::SELECT };
            for field in &fields {
                rights.require(target.columns()[field.slot].id, required)?;
            }
        }
        let insert = if let Some(columns) = columns {
            let assignments = fields
                .iter()
                .enumerate()
                .map(|(index, field)| {
                    let column = &columns[field.slot];
                    Assignment {
                        column: CatalogColumnId(column.id),
                        target_type: column.sql_type.clone(),
                        value: AssignmentValue::Scalar(Expr::Parameter(BoundParameter::Prepare {
                            index,

                            sql_type: Some(field.logical.clone()),
                        })),
                    }
                })
                .collect();
            let plan = codegen::plan_write(
                BoundWrite::Insert { rows: vec![assignments], on_conflict_do_nothing: false }, &columns,
            )?;
            crate::write::check_default_privileges(access.resolver()?, &columns)?;
            Some(plan.operation)
        } else {
            None
        };
        let path = match syntax.direction {
            CopyDirection::FromFile(path) => Some(std::str::from_utf8(path)?.to_owned()),
            _ => None,
        };
        Ok(CopyRequest {
            details,
            json: syntax.json,
            predicate,
            csv: syntax.csv,
            header: syntax.header,
            table,
            fields,
            insert,
            path,
            implicit,
        })
    }

    pub fn cancel_copy(&mut self, copy: CopyRequest) -> error::Result<()> {
        if copy.implicit {
            self.transaction(TransactionCommand::Rollback)?;
        }
        Ok(())
    }

    pub fn copy_from(
        &mut self,
        copy: CopyRequest,
        source: &mut (impl BufRead + Seek),
    ) -> error::Result<u64> {
        let (count, changes) =
            self.with_statement(copy.implicit, |session, access, writer, control, pending| {
                source.rewind()?;
                let target = copy.table.target();
                let _active = session.use_relation(target.oid());
                writer.details.clone_from(&copy.details);
                let functions = super::functions::Calls::new(session, access);
                if let Target::Table(table) = target {
                    writer.prepare_references(session.instance.catalog()?, table)?;
                    writer.transitions.bind(table, table, TriggerEvent::Insert)?;
                }
                let events = super::trigger::StatementEvents::single(TriggerEvent::Insert);
                let mut after = super::trigger::AfterQueue::default();
                after.begin(writer, target, &events, pending)?;
                let count = functions.evaluate(|eval| match target {
                    Target::Table(table) => copy.consume(access.resolver()?, source, &mut writer.direct(), table, eval, control),
                    Target::View(view) => {
                        let mut rows = ViewRows {
                            action: None,
                            writer, access, checks: &[], eval, control, old: None, captured: &[],
                        };
                        copy.consume(access.resolver()?, source, &mut rows, view, eval, control)
                    }
                })?;
                after.submit(writer, target, &events, pending)?;
                after.finish(access, writer, pending)?;
                Ok((count, functions.changes()))
            })?;
        self.publish_settings(changes);
        Ok(count)
    }

    pub fn copy_to(&mut self, copy: CopyRequest, output: &mut impl Write) -> error::Result<()> {
        let result = (|| {
            let table = copy.table.stored()?;
            let access = self.read_access()?;
            let base = self.instance.engine().read(
                table.leaf()?.base.tablet,
                &access.snapshot,
                None,
            )?;
            let mut rows = row_store::scan(table.codec(), &base, None, None)?;
            if copy.header {
                csv::write_header(&copy, output)?;
            }
            let functions = super::functions::Calls::new(self, &access);
            while let Some(row) = rows.advance()? {
                if !table.policy_allows(row.values(), false)? { continue; }
                if copy.json {
                    output.write_all(b"{")?;
                    for (index, field) in copy.fields.iter().enumerate() {
                        if index != 0 {
                            output.write_all(b",")?;
                        }
                        let name = &table.codec().columns()[field.slot].name;
                        serde_json::to_writer(&mut *output, std::str::from_utf8(name)?)?;
                        let value = functions.to_json(&row.values()[field.slot], field.ty)?;
                        write!(output, ":{value}")?;
                    }
                    output.write_all(b"}\n")?;
                } else {
                    text::write_row(&copy, row.values(), output)?;
                }
            }
            output.flush()?;
            Ok(())
        })();
        if copy.implicit {
            self.transaction(if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            })?;
        }
        result
    }
}
