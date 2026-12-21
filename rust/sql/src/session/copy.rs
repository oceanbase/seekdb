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

use super::{Reply, Session, TransactionCommand};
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
    table: Relation,
    fields: Vec<Field>,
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
}

fn fields(table: &Relation, columns: &[parser::Node], input: bool) -> error::Result<Vec<Field>> {
    let schema = table.codec().columns();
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
                            table.name
                        ),
                    )
                })?;
            if input && column.generated {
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
            let ty = logical.builtin().ok_or_else(sql_error::unsupported)?;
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
        let (table, write, reads) = match syntax.direction {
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
                (table, None, reads)
            }
            _ => {
                if self
                    .active
                    .as_ref()
                    .is_some_and(engine::Transaction::is_read_only)
                {
                    return Err(error::transaction::Failure::ReadOnly.into());
                }
                let write = access.write_target(source, &crate::WriteKind::Insert, None)?;
                if write.via_view {
                    let mut report = Diagnostic::error(
                        SqlState::WRONG_OBJECT_TYPE,
                        format!("cannot copy to view \"{}\"", std::str::from_utf8(source.name)?),
                    );
                    report.hint = Some("To enable copying to a view, provide an INSTEAD OF INSERT trigger.".into());
                    return Err(report.into());
                }
                (access.resolve(&write.handle)?, Some(write), None)
            }
        };
        let fields = fields(&table, syntax.columns, write.is_some())?;
        if let Some(columns) = reads.as_ref().or_else(|| write.as_ref()?.access.as_ref()) {
            use sql_types::postgres::acl::Privileges;
            let required = if write.is_some() { Privileges::INSERT } else { Privileges::SELECT };
            for field in &fields {
                columns.require(table.codec().columns()[field.slot].id, required)?;
            }
        }
        let details = write.as_ref().map(|write| {
            write.row_details(|| fields.iter().map(|field| write.columns[field.slot].id))
        }).unwrap_or_default();
        let insert = if let Some(write) = write {
            let assignments = fields
                .iter()
                .enumerate()
                .map(|(index, field)| {
                    let column = &write.columns[field.slot];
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
            Some(
                codegen::plan_write(BoundWrite::Insert(vec![assignments]), &write.columns)?
                    .operation,
            )
        } else {
            None
        };
        let path = match syntax.direction {
            CopyDirection::FromFile(path) => Some(std::str::from_utf8(path)?.to_owned()),
            _ => None,
        };
        Ok(CopyRequest {
            details,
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
                let plan = copy.insert.as_ref().ok_or_else(sql_error::invalid_row)?;
                let table = &copy.table;
                writer.details.clone_from(&copy.details);
                let functions = super::functions::Calls::new(session, access);
                let catalog = session.instance.catalog()?;
                writer.prepare_references(catalog, table)?;
                session.fire_triggers(writer, table, TriggerEvent::Insert, true)?;
                let count = functions.evaluate(|eval| {
                    text::read_rows(&copy, source, |values| {
                        executor::execute_write(plan, values, &mut writer.direct(), table, eval, control)
                            .map(drop)
                            .map_err(|e| crate::diagnostic::with_assignment_target(e, table))
                    })
                })?;
                session.finish_writes(access, writer, pending)?;
                session.fire_triggers(writer, table, TriggerEvent::Insert, false)?;
                Ok((count, functions.changes()))
            })?;
        self.publish_settings(changes);
        Ok(count)
    }

    pub fn copy_to(&mut self, copy: CopyRequest, output: &mut impl Write) -> error::Result<()> {
        let result = (|| {
            let access = self.read_access()?;
            let base = self.instance.engine().read(
                copy.table.leaf()?.base.tablet,
                &access.snapshot,
                None,
            )?;
            let mut rows = row_store::scan(copy.table.codec(), &base, None, None)?;
            if copy.header {
                csv::write_header(&copy, output)?;
            }
            let acl_slot = copy.table.is_system().then(|| copy.fields.iter()
                .find(|f| f.ty == Oid::ACLITEM_ARRAY).map(|f| f.slot)).flatten();
            let acl_column = access.acl_column(acl_slot)?;
            while let Some(row) = rows.advance()? {
                let row = if let Some(column) = acl_column {
                    column.render_row(row, copy.table.codec().layout())?
                } else { row };
                text::write_row(&copy, row.values(), output)?;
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
