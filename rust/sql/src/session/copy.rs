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

mod binary;
mod csv;
mod options;
use options::Options;
use crate::system_view::CopyActivity;
mod text;

use super::{Reply, Session, TransactionCommand, trigger::Target, write::ViewRows};
use crate::write::{ModifyTarget, ViewCommand};
use catalog::{Relation, TriggerEvent};
use catalog_types::ColumnVisibility;
use physical_plan::write::{Assignment as WriteAssignment, WriteOperation, WriteValue};
use parser::{CopyDirection, CopySyntax};
use query::{Assignment, AssignmentValue, BoundParameter, BoundWrite, CatalogColumnId, Expr};
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType, postgres::Encoding};
use std::io::{BufRead, Seek, Write};

/// A CSV record can span several lines. Preserve its boundary for CopyData.
pub trait CopyOutput {
    fn record(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    fn flush(&mut self) -> std::io::Result<()>;
}

pub struct CopySummary {
    pub columns: usize,
    pub rows: usize,
    pub leading_notices: Vec<super::Notice>,
}

struct Field {
    slot: usize,
    ty: Oid,
    logical: SqlType,
    checks: Vec<catalog::Check>,
    io: Option<catalog::TypeIo>,
    force_quote: bool,
    force_null: bool,
    force_not_null: bool,
}

/// The session holds the relation lock from the protocol handshake until
/// completion. A replayable input lets the normal statement retry loop handle
/// row conflicts without asking the client to retransmit.
pub struct CopyRequest {
    implicit: bool,
    operation: Operation,
}

enum Operation {
    Table(TableCopy),
    Query(QueryCopy),
}

struct QueryCopy {
    node: parser::Node,
    source: Vec<u8>,
    settings: crate::CompileSettings,
    options: Options,
    path: Option<String>,
}

struct CopyInsert {
    layout: physical_expr::WorkspaceLayout,
    row: Vec<WriteAssignment>,
    // Indexed by input position, independent of the target column order.
    defaults: Vec<Option<WriteValue>>,
}

struct TableCopy {
    table: ModifyTarget<Relation>,
    fields: Vec<Field>,
    options: Options,
    predicate: Option<std::sync::Arc<physical_expr::PhysicalExpr>>,
    details: crate::diagnostic::RowDetails,
    insert: Option<CopyInsert>,
    path: Option<String>,
}
impl CopyRequest {
    pub fn binary(&self) -> bool {
        match &self.operation {
            Operation::Table(copy) => copy.options.binary,
            Operation::Query(copy) => copy.options.binary,
        }
    }

    pub fn input_columns(&self) -> Option<usize> {
        match &self.operation {
            Operation::Table(copy) if copy.insert.is_some() => Some(copy.fields.len()),
            _ => None,
        }
    }

    pub fn path(&self) -> Option<&str> {
        match &self.operation {
            Operation::Table(copy) => copy.path.as_deref(),
            Operation::Query(copy) => copy.path.as_deref(),
        }
    }
}

impl TableCopy {
    fn consume<W: executor::StatementWriter<Error = error::Error>>(
        &self, access: &crate::rows::Access<'_>, source: &mut impl BufRead, writer: &mut W, target: &W::Storage,
        eval: physical_expr::EvalContext<'_>, control: executor::ExecContext<'_>,
        session: &Session, progress: &CopyActivity,
    ) -> error::Result<u64> {
        let Some(plan) = &self.insert else {
            return Err(sql_error::invalid_row());
        };
        let mut count = 0;
        let mut row = plan.row.clone();
        let workspace = plan.layout.workspace(0);
        let insert = |values: &[values::ScalarValue], markers: &[usize]| {
            for &i in markers {
                row[i].value.clone_from(plan.defaults[i].as_ref().ok_or_else(sql_error::invalid_row)?);
            }
            let (_, written) = executor::execute_insert(std::slice::from_ref(&row), &workspace, values, writer, target, eval, control,
                |writer, row| {
                    if let Some(predicate) = &self.predicate {
                        let test = predicate.evaluate_with_values(row, &[], eval)?;
                        if test.as_i64().map_err(physical_expr::Error::from)? != Some(1) {
                            progress.advance(0, 0, 1, 0);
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
            for &i in markers {
                row[i].value.clone_from(&plan.row[i].value);
            }
            progress.advance(0, written, 0, 0);
            count += written;
            Ok(())
        };
        if self.options.binary {
            binary::read_rows(&self.fields, self.options.encoding, access.resolver()?, source, progress, eval, insert)?;
        } else {
            text::read_rows(self, access, source, session, progress, eval, insert)?;
        }
        Ok(count)
    }
}

fn field_type(logical: &SqlType) -> error::Result<Oid> {
    let ty = logical.base_type();
    if ty.is_named_enum() { Ok(ty.oid()) } else { ty.builtin().ok_or_else(sql_error::unsupported) }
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
            let ty = field_type(&logical)?;
            Ok(Field { slot, ty, logical, checks: Vec::new(), io: None, force_quote: false, force_null: false, force_not_null: false })
        })
        .collect()
}

fn bind_flags(
    options: &Options, fields: &mut [Field], names: &[&[u8]], schema: &[catalog_types::Column],
) -> error::Result<()> {
    if options.binary { binary::validate(fields)?; }
    let quote = options.force_quote.resolve("FORCE_QUOTE", names, schema)?;
    let null = options.force_null.resolve("FORCE_NULL", names, schema)?;
    let not_null = options.force_not_null.resolve("FORCE_NOT_NULL", names, schema)?;
    for (i, field) in fields.iter_mut().enumerate() {
        field.force_quote = quote[i];
        field.force_null = null[i];
        field.force_not_null = not_null[i];
    }
    Ok(())
}

// Table scans and query results share the framing and encoding of one stream.
// Only a successful export writes the trailer and flushes the destination.
struct CopyWriter<'a> {
    sink: &'a mut dyn CopyOutput,
    options: &'a Options,
    progress: &'a CopyActivity,
}

impl<'a> CopyWriter<'a> {
    fn start(
        sink: &'a mut dyn CopyOutput, options: &'a Options, progress: &'a CopyActivity,
    ) -> error::Result<Self> {
        let mut writer = Self { sink, options, progress };
        if options.binary {
            writer.record(binary::HEADER, false)?;
        }
        if options.force_array {
            writer.record(b"[\n", false)?;
        }
        Ok(writer)
    }

    fn record(&mut self, bytes: &[u8], data: bool) -> error::Result<()> {
        // Binary frames already contain individually encoded field payloads.
        let encoded;
        let bytes = if self.options.binary || matches!(self.options.encoding, Encoding::Utf8 | Encoding::SqlAscii) {
            bytes
        } else {
            encoded = sql_function::conversion::encode_text(self.options.encoding, std::str::from_utf8(bytes)?)
                .map_err(physical_expr::Error::from)?;
            &encoded[..]
        };
        self.sink.record(bytes)?;
        self.progress.advance(bytes.len(), data.into(), 0, 0);
        Ok(())
    }

    fn finish(mut self) -> error::Result<()> {
        if self.options.binary {
            self.record(binary::TRAILER, false)?;
        }
        if self.options.force_array {
            self.record(b"]\n", false)?;
        }
        self.sink.flush()?;
        Ok(())
    }
}

impl Session {
    fn copy_encoding(&self, encoding: Option<&[u8]>) -> error::Result<Encoding> {
        let name = match encoding {
            Some(name) => std::str::from_utf8(name)?,
            None => match self.settings.get(super::Key::ClientEncoding) {
                Some(super::Setting::Text(name)) => name.as_ref(),
                _ => return Err(sql_error::invalid_row()),
            },
        };
        Encoding::parse(name).ok_or_else(|| Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
            r#"argument to option "encoding" must be a valid encoding name"#).into())
    }

    fn copy_path(&self, path: &[u8]) -> error::Result<String> {
        if !self.execution_settings().superuser() {
            return Err(Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE, "permission denied to COPY file").into());
        }
        Ok(std::str::from_utf8(path)?.to_owned())
    }

    fn check_copy_rules(&self, query: &parser::Node) -> error::Result<()> {
        use catalog::TriggerEvent::*;
        let Some((target, event)) = query.simple_insert_target().map(|(t, _)| (t, Insert))
            .or_else(|| query.as_update()?.sources().first()?.as_named_table().map(|t| (t, Update)))
            .or_else(|| query.as_delete()?.sources().first()?.as_named_table().map(|t| (t, Delete)))
        else { return Ok(()) };
        let access = self.read_access()?;
        let resolver = access.resolver()?;
        let name = crate::rows::table_name((&target).into())?;
        let Some(table) = resolver.relation(name)? else { return Ok(()) };
        if !table.has_write_rules()? { return Ok(()); }
        let message = if let Some(rule) = resolver.statement_rule(table.oid(), event)? {
            match rule.actions.as_slice() {
                [] if rule.instead => "DO INSTEAD NOTHING rules are not supported for COPY",
                [] => return Ok(()),
                _ if !rule.instead => "DO ALSO rules are not supported for COPY",
                _ if rule.condition.is_some() => "conditional DO INSTEAD rules are not supported for COPY",
                [_, _, ..] => "multi-statement DO INSTEAD rules are not supported for COPY",
                [catalog::StatementAction::Notify(_)] => "COPY query must not be a utility command",
                [_] => "COPY query must have a RETURNING clause",
            }
        } else if resolver.row_rules(table.oid(), event)?.iter().any(|rule| rule.target.is_some()) {
            "DO ALSO rules are not supported for COPY"
        } else { return Ok(()) };
        Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, message).into())
    }

    pub(super) fn prepare_copy_query(
        &mut self, copy: parser::CopyQuerySyntax<'_>, source: &[u8], settings: crate::CompileSettings,
    ) -> error::Result<Reply> {
        if copy.query.kind() == parser::NodeKind::CreateTable {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, "COPY (SELECT INTO) is not supported").into());
        }
        if copy.query.kind() != parser::NodeKind::Select {
            let returning = copy.query.returning_projection();
            self.check_copy_rules(returning.as_ref().map_or(copy.query, |(write, _)| write))?;
            if returning.is_none() && !copy.query.merge_returns_rows() {
                return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED, "COPY query must have a RETURNING clause").into());
            }
        }
        let operation = Operation::Query(QueryCopy {
            node: copy.query.copy_subtree(), source: source.to_vec(), settings,
            options: Options::parse(self, copy.options, false)?,
            path: copy.path.map(|path| self.copy_path(path)).transpose()?,
        });
        self.begin_copy(|_| Ok(operation))
    }

    pub(super) fn prepare_copy(&mut self, syntax: CopySyntax<'_>) -> error::Result<Reply> {
        self.begin_copy(|session| session.bind_copy(syntax).map(Operation::Table))
    }

    fn begin_copy(&mut self, bind: impl FnOnce(&Self) -> error::Result<Operation>) -> error::Result<Reply> {
        self.mode_fixed = true;
        let implicit = self.active.is_none();
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(!implicit)?);
        }
        let result = bind(self);
        if result.is_err() && implicit {
            self.transaction(TransactionCommand::Rollback)?;
        }
        result.map(|operation| Reply::Copy(Box::new(CopyRequest { operation, implicit })))
    }

    fn bind_copy(&self, syntax: CopySyntax<'_>) -> error::Result<TableCopy> {
        let input = matches!(syntax.direction, CopyDirection::FromStdin | CopyDirection::FromFile(_));
        if !input && syntax.filter.is_some() {
            let mut report = Diagnostic::error(SqlState::SYNTAX_ERROR, "WHERE clause not allowed with COPY TO");
            report.hint = Some("Try the COPY (SELECT ... WHERE ...) TO variant.".into());
            return Err(report.at_offset(syntax.where_offset).into());
        }
        let options = Options::parse(self, syntax.options, input)?;
        let access = self.read_access()?;
        let source = crate::TableReference {
            name: syntax.table.table.as_text(),
            schema: syntax.table.schema.map(parser::Node::as_text),
        };
        if options.freeze { access.check_copy_freeze(source)?; }
        let (table, mut fields, columns, rights, details) = match syntax.direction {
            CopyDirection::ToStdout | CopyDirection::ToFile(_) => {
                let (table, reads) = access.copy_source(source)?;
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
                        if options.freeze {
                            if self.activity.cursors.borrow().has_active_portals() {
                                return Err(Diagnostic::error(SqlState::INVALID_TRANSACTION_STATE,
                                    "cannot perform COPY FREEZE because of prior transaction activity").into());
                            }
                            // A new heap is published atomically with its data.
                            // Committed versions use commit sequence numbers,
                            // with no wrapping tuple XIDs requiring later vacuum.
                            if !access.snapshot.owns_current_tablet(table.leaf()?.base.tablet)? {
                                return Err(Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                                    "cannot perform COPY FREEZE because the table was not created or truncated in the current subtransaction").into());
                            }
                        }
                        Some(table)
                    }
                    ModifyTarget::View(_) if options.freeze => return Err(Diagnostic::error(
                        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        "cannot perform COPY FREEZE because the table was not created or truncated in the current subtransaction").into()),
                    ModifyTarget::View(_) => None,
                };
                let schema = stored.as_ref().map_or(write.catalog.columns.as_slice(), |t| t.codec().columns());
                let mut fields = fields(schema, std::str::from_utf8(source.name)?, syntax.columns)?;
                for field in &mut fields {
                    if field.logical.is_domain() {
                        field.checks = access.resolver()?.domain_input_checks(field.logical.oid())?;
                    }
                }
                let details = write.row_details(|| fields.iter().map(|field| write.columns[field.slot].id));
                let table = match write.handle {
                    ModifyTarget::Table(_) => ModifyTarget::Table(stored.ok_or_else(sql_error::invalid_row)?),
                    ModifyTarget::View(view) => ModifyTarget::View(view),
                };
                (table, fields, Some(write.columns), write.access, details)
            }
        };
        let target = table.target();
        for field in &mut fields {
            field.io = access.resolver()?.type_io(&field.logical, input)?;
        }
        let predicate = if let Some(filter) = syntax.filter {
            let name = catalog::TableName { schema: target.schema()?, table: target.name() };
            let metadata = match target {
                Target::Table(t) => t.metadata(),
                Target::View(v) => v.metadata.clone(),
            };
            let snapshot;
            let resolver = if let Some(tx) = self.active.as_ref() {
                snapshot = self.instance.engine().catalog_snapshot(tx)?;
                self.instance.catalog()?.resolver(&snapshot).with_search_path(access.path)
            } else {
                access.resolver()?
            };
            let context = self.compile_settings().binding(name.schema.as_bytes(), false);
            let bound = binding::bind_row_expression(
                filter, metadata, name.table.as_bytes(), context, &binding::state::Binder::simple(resolver),
                query::RowExpressionKind::CopyWhere,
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
            Some(plan_builder::build_row_expression(&bound, &slots)?)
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
            // An empty VALUES row lowers all defaults, including supplied
            // columns which can switch to DEFAULT on a per-record basis.
            let mut rows = vec![assignments];
            if options.default.is_some() { rows.push(Vec::new()); }
            let plan = crate::write::plan_write(
                BoundWrite::Insert(query::InsertValues { rows, on_conflict_do_nothing: false }), &columns,
            )?;
            crate::write::check_default_privileges(access.resolver()?, &columns)?;
            let WriteOperation::Insert { mut rows, layout, .. } = plan.operation else {
                return Err(sql_error::invalid_row());
            };
            let all = if options.default.is_some() { rows.pop() } else { None };
            let row = rows.pop().ok_or_else(sql_error::invalid_row)?;
            let needed = all.as_deref().unwrap_or(&row[fields.len()..]);
            for assignment in needed {
                let col = &columns[assignment.slot.0];
                let (plan_builder::ColumnDefault::Expression { value, .. }, WriteValue::Expression(program))
                    = (&col.default, &assignment.value) else { continue };
                    if (col.sql_type.is_varchar() || col.sql_type.is_char())
                    && !value.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable)
                {
                    let site = physical_expr::AssignmentSite { column: col.id, row: 1 };
                    physical_expr::with_standalone_context(|eval| program.evaluate_without_row(&[],
                        physical_expr::EvalContext { assignment_site: Some(site), ..eval }))
                        .map_err(|err| crate::diagnostic::with_assignment_columns(
                            err.into(), target.name(), target.columns()))?;
                }
            }
            let defaults = fields.iter().map(|field| needed.iter()
                .find(|a| a.slot.0 == field.slot).map(|a| a.value.clone())).collect();
            Some(CopyInsert { row, defaults, layout })
        } else {
            None
        };
        let path = match syntax.direction {
            CopyDirection::FromFile(path) | CopyDirection::ToFile(path) => Some(self.copy_path(path)?),
            _ => None,
        };
        let names: Vec<_> = fields.iter().map(|f| table.target().columns()[f.slot].name.as_slice()).collect();
        bind_flags(&options, &mut fields, &names, table.target().columns())?;
        Ok(TableCopy {
            details,
            options,
            predicate,
            table,
            fields,
            insert,
            path,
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
        let implicit = copy.implicit;
        let Operation::Table(copy) = copy.operation else { return Err(sql_error::invalid_row()) };
        let (count, changes) =
            self.with_statement(implicit, |session, access, writer, control, pending| {
                let total = if copy.path.is_some() { source.seek(std::io::SeekFrom::End(0))? } else { 0 };
                source.rewind()?;
                let target = copy.table.target();
                let progress = CopyActivity::start(&session.backend_activity, target.oid().0, true, copy.path.is_some(), total);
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
                    Target::Table(table) => copy.consume(access, source, &mut writer.statement(&[], eval), table, eval, control, session, &progress),
                    Target::View(view) => {
                        let mut rows = ViewRows {
                            terms: None, joined: None, action: None,
                            writer, access, checks: &[], eval, control, old: None, captured: &[],
                        };
                        copy.consume(access, source, &mut rows, view, eval, control, session, &progress)
                    }
                })?;
                after.submit(writer, target, &events, pending)?;
                after.finish(access, writer, pending)?;
                Ok((count, functions.changes()))
            })?;
        self.publish_settings(changes)?;
        Ok(count)
    }

    pub fn copy_to(&mut self, copy: CopyRequest, sink: &mut dyn CopyOutput) -> error::Result<CopySummary> {
        let result = (|| {
            let copy = match copy.operation {
                Operation::Table(table) => table,
                Operation::Query(query) => return self.export_query(query, sink),
            };
            let table = copy.table.stored()?;
            let progress = CopyActivity::start(&self.backend_activity, table.oid().0, false, copy.path.is_some(), 0);
            let access = self.read_access()?;
            let mut bytes = Vec::new();
            let output = &mut bytes;
            let mut count = 0;
            let mut writer = CopyWriter::start(sink, &copy.options, &progress)?;
            if copy.options.header != 0 {
                text::write_header(&copy.options, copy.fields.iter().map(|f| table.codec().columns()[f.slot].name.as_slice()), output)?;
                writer.record(output, false)?;
                output.clear();
            }
            let functions = super::functions::Calls::new(self, &access);
            // COPY uses the root column order and policies even across
            // multiple levels of attached partitions with dropped attributes.
            for leaf in table.leaves() {
                let read = self.instance.engine().read(leaf.leaf()?.base.tablet, &access.snapshot, None)?;
                let mut rows = row_store::scan(leaf.codec(), &read, None, None)?;
                while let Some(row) = rows.advance()? {
                    let row = leaf.parent_row(table.codec().layout(), row)?;
                    if !table.policy_allows(row.values(), false)? { continue; }
                    if copy.options.force_array { output.push(if count == 0 { b' ' } else { b',' }); }
                    if copy.options.binary {
                        binary::write_row(&copy.fields, copy.options.encoding, row.values(), output)?;
                    } else if copy.options.json {
                        output.write_all(b"{")?;
                        for (index, field) in copy.fields.iter().enumerate() {
                            if index != 0 {
                                output.write_all(b",")?;
                            }
                            let name = &table.codec().columns()[field.slot].name;
                            serde_json::to_writer(&mut *output, std::str::from_utf8(name)?)?;
                            let datum = &row.values()[field.slot];
                            if let Some(io) = field.io.as_ref().filter(|_| !datum.is_null()) {
                                let bytes = datum.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                                let text = self.type_io(access.owner, io, Some(bytes))?;
                                output.push(b':');
                                serde_json::to_writer(&mut *output, std::str::from_utf8(&text)?)?;
                                continue;
                            }
                            let value = functions.to_json(datum, field.ty)?;
                            write!(output, ":{value}")?;
                        }
                        output.write_all(b"}\n")?;
                    } else {
                        text::write_row(&copy.fields, &copy.options, row.values(), output, |io, bytes| {
                            self.type_io(access.owner, io, Some(bytes))
                        })?;
                    }
                    writer.record(output, true)?;
                    output.clear();
                    count += 1;
                }
            }
            writer.finish()?;
            Ok(CopySummary { columns: copy.fields.len(), rows: count, leading_notices: Vec::new() })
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

    fn export_query(&mut self, copy: QueryCopy, sink: &mut dyn CopyOutput) -> error::Result<CopySummary> {
        let progress = CopyActivity::start(&self.backend_activity, 0, false, copy.path.is_some(), 0);
        let clock = self.statement_clock();
        let mut fields = None;
        let mut count = 0;
        let mut bytes = Vec::new();
        let mut writer = CopyWriter::start(sink, &copy.options, &progress)?;
        let mut emit = |columns: &[crate::SelectColumn], rows: Vec<Vec<values::ScalarValue>>, names: super::ObjectNames<'_>| {
            let output = &mut bytes;
            if fields.is_none() {
                let mut schema = Vec::with_capacity(columns.len());
                for (slot, column) in columns.iter().enumerate() {
                    let logical = column.descriptor.sql_type.clone();
                    let ty = field_type(&logical)?;
                    let io = names.output_function(&logical)?;
                    schema.push(Field { slot, ty, logical, checks: Vec::new(), io, force_quote: false, force_null: false, force_not_null: false });
                }
                let names: Vec<_> = columns.iter().map(|c| c.name.as_slice()).collect();
                bind_flags(&copy.options, &mut schema, &names, &[])?;
                if copy.options.header != 0 {
                    text::write_header(&copy.options, columns.iter().map(|c| c.name.as_slice()), output)?;
                    writer.record(output, false)?;
                    output.clear();
                }
                fields = Some(schema);
            }
            let schema = fields.as_deref().ok_or_else(sql_error::invalid_row)?;
            for row in rows {
                if copy.options.force_array { output.push(if count == 0 { b' ' } else { b',' }); }
                if copy.options.binary {
                    binary::write_row(schema, copy.options.encoding, &row, output)?;
                } else if copy.options.json {
                    let access = match names.labels {
                        Some(super::Labels::Live(_, access)) => Some(access),
                        _ => None,
                    };
                    output.push(b'{');
                    for (i, field) in schema.iter().enumerate() {
                        if i > 0 { output.push(b','); }
                        serde_json::to_writer(&mut *output, std::str::from_utf8(&columns[i].name)?)?;
                        let datum = &row[field.slot];
                        if field.io.is_some() && !datum.is_null() {
                            let bytes = datum.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                            output.push(b':');
                            serde_json::to_writer(&mut *output, &names.native_text(&field.logical, bytes)?)?;
                            continue;
                        }
                        let value = super::functions::json_value(access, &clock, datum, field.ty)?;
                        write!(output, ":{value}")?;
                    }
                    output.extend_from_slice(b"}\n");
                } else {
                    text::write_row(schema, &copy.options, &row, output, |io, bytes| names.render_native(io, bytes))?;
                }
                writer.record(output, true)?;
                output.clear();
                count += 1;
            }
            Ok(())
        };
        let node = &copy.node;
        let source = &copy.source;
        let settings = copy.settings;
        let notices = if node.kind() == parser::NodeKind::Select {
            self.read(crate::QuerySource { node, source, settings }, None, None, &mut emit)?;
            self.notices.get_mut().len()
        } else {
            let (_, notices) = self.write(crate::WriteSource { node, source, settings }, None, &mut emit)?;
            notices
        };
        writer.finish()?;
        Ok(CopySummary {
            columns: fields.ok_or_else(sql_error::invalid_row)?.len(),
            rows: count,
            leading_notices: self.take_notices(..notices).collect(),
        })
    }
}
