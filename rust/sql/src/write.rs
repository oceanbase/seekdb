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

use binding::StatementContext;
use catalog_types::Table;
use executor::plan::write::WriteOperation;
use sql_types::SqlType;

use crate::{catalog::Snapshot, TableReference, WriteSource};

mod returning;
pub(crate) use returning::{Returning, RowOutput};
mod view;
pub(crate) use view::{WriteView, ViewCheck};

pub use binding::WriteKind;
pub use codegen::{ColumnDefault, WriteColumn};

pub(crate) struct WriteTable<T> {
    pub via_view: bool,
    pub base_reads: Option<catalog::ColumnAccess>,
    pub views: Vec<WriteView>,
    pub access: Option<catalog::ColumnAccess>,
    pub virtuals: query::VirtualColumns,
    pub handle: T,
    pub catalog: Table,
    pub name: Vec<u8>,
    pub columns: Vec<WriteColumn>,
}

impl<T> WriteTable<T> {
    pub(crate) fn row_details<I: Iterator<Item = u64>>(&self, modified: impl FnOnce() -> I) -> crate::diagnostic::RowDetails {
        use crate::diagnostic::RowDetails;
        let access = if self.via_view {
            // Explicit rules need their own target mapping for diagnostics.
            if self.views.is_empty() { return RowDetails::Hidden; }
            &self.base_reads
        } else {
            &self.access
        };
        let Some(access) = access else { return RowDetails::All };
        RowDetails::restricted(access, &self.catalog.columns, modified())
    }
}

pub(crate) struct CompiledWrite<T> {
    pub current_row: Option<values::ScalarValue>,
    pub details: crate::diagnostic::RowDetails,
    pub table: T,
    pub kind: WriteKind,
    pub returning: Option<Returning>,
    operation: WriteOperation,
    checks: Vec<ViewCheck>,
    parameter_types: std::collections::BTreeMap<usize, SqlType>,
}

pub fn prepare_write<T>(
    resolver: ::catalog::Resolver<'_, '_>,
    statement: WriteSource<'_>, parameters: crate::catalog::Parameters<'_>,
    input_types: Option<&[Option<SqlType>]>,
    resolve: impl FnOnce(TableReference<'_>, &WriteKind) -> error::Result<WriteTable<T>>,
) -> error::Result<CompiledWrite<T>> {
    let WriteSource { node, source, settings, returning } = statement;
    let target = binding::write_target(node).ok_or_else(sql_error::unsupported)?;
    let table = resolve((&target.source).into(), &target.kind)?;
    let input = table.views.last().map_or(&table.catalog, |v| &v.metadata);
    let context = StatementContext {
        query: settings.binding(&input.schema, false),
        safe_updates: false,
    };
    let lookup = |name: &catalog_types::TableName<'_>| {
        let matches = catalog_types::name_matches(true, &input.schema, name.schema)
            && catalog_types::name_matches(true, &table.name, name.name);
        Ok::<_, error::Error>(if matches {
            catalog_types::RelationLookup::Table(input.clone())
        } else {
            catalog_types::RelationLookup::Missing
        })
    };
    let snapshot = Snapshot::new(lookup, parameters, resolver);
    let row = input_types.map(|types| Snapshot::new(lookup, crate::catalog::Parameters::Prepared(types), resolver));
    let mut bound = target.bind(node, source, context, row.as_ref().unwrap_or(&snapshot))?.ok_or_else(sql_error::unsupported)?;
    if let Some(access) = &table.access {
        check_write_columns(access, &bound)?;
    }
    let returning = returning.map(|items| {
        let query = binding::bind_native_read(items, source, settings.binding(&input.schema, false), &snapshot)?
            .ok_or_else(sql_error::unsupported)?;
        Returning::compile(query, &table, resolver)
    }).transpose()?;
    let mut checks = view::ViewChecks::default();
    let mut layers = table.views.iter().rev().peekable();
    while let Some(view) = layers.next() {
        let destination = layers.peek().map_or(&table.catalog, |v| &v.metadata);
        view.project(resolver, destination, &mut bound, &mut checks)?;
    }
    let checks = checks.compile(&table.columns, &table.virtuals, resolver)?;
    let details = table.row_details(|| {
        let assignments = match &bound {
            query::BoundWrite::Insert(rows) => rows.first().map(Vec::as_slice).unwrap_or_default(),
            query::BoundWrite::Update { assignments, .. } => assignments.as_slice(),
            query::BoundWrite::Delete { .. } => &[],
        };
        assignments.iter().map(|a| a.column.0)
    });
    if table.columns.iter().any(|column| matches!(column.default, ColumnDefault::Identity { .. })) {
        apply_identity_override(&table, &mut bound, node.identity_override())?;
    }
    rewrite::expand_write(&mut bound, &table.virtuals);
    // Binding preserves assignment order. PostgreSQL rejects a second
    // assignment to the same column once the full statement is resolved.
    if let query::BoundWrite::Update { assignments, .. } = &bound {
        let mut seen = std::collections::HashSet::new();
        for assignment in assignments {
            let id = assignment.column.0;
            if !seen.insert(id) {
                return Err(duplicate_assignment(&table.catalog, id));
            }
        }
    }
    let primary = table.columns.iter().find(|column| column.primary).map(|column| column.id);
    let planned = optimizer::access::optimize_write(bound, primary);
    let codegen::LoweredWrite { operation, parameter_types } = codegen::generate_write(planned, &table.columns)?;
    // Lowering instantiates only defaults that a VALUES row or an explicit
    // DEFAULT assignment actually uses. An overridden default needs no grant.
    for column in &table.columns {
        if let ColumnDefault::Expression { value, program } = &column.default {
            if program.get().is_some() {
                for oid in value.called_functions() {
                    resolver.require_execute(oid)?;
                }
            }
        }
    }
    Ok(CompiledWrite {
        current_row: None,
        returning,
        checks,
        details,
        table: table.handle,
        kind: target.kind,
        operation,
        parameter_types,
    })
}

fn duplicate_assignment(table: &Table, id: u64) -> error::Error {
    let Some(column) = table.columns.iter().find(|c| c.id == id) else {
        return sql_error::invalid_row();
    };
    let name = String::from_utf8_lossy(&column.name);
    sql_error::Diagnostic::error(
        sql_error::SqlState::SYNTAX_ERROR,
        format!(r#"multiple assignments to same column "{name}""#),
    ).into()
}

/// Check the statement's own references before expanding generated
/// expressions or filling omitted columns with defaults.
fn check_write_columns(access: &catalog::ColumnAccess, write: &query::BoundWrite) -> error::Result<()> {
    use sql_types::postgres::acl::Privileges;
    let mut reads = std::collections::BTreeSet::new();
    let filter = match write {
        query::BoundWrite::Insert(rows) => {
            for assignment in rows.iter().flatten() {
                access.require(assignment.column.0, Privileges::INSERT)?;
            }
            return Ok(());
        }
        query::BoundWrite::Update { filter, assignments } => {
            for assignment in assignments {
                access.require(assignment.column.0, Privileges::UPDATE)?;
                for expr in assignment.value.expressions() {
                    expr.read_columns(&mut reads);
                }
            }
            filter
        }
        query::BoundWrite::Delete { filter } => filter,
    };
    for predicate in filter {
        predicate.for_each_child(|expr| {
            expr.read_columns(&mut reads);
        });
    }
    for id in reads {
        access.require(id, Privileges::SELECT)?;
    }
    Ok(())
}

fn apply_identity_override<T>(
    table: &WriteTable<T>, write: &mut query::BoundWrite, overriding: Option<parser::IdentityOverride>,
) -> error::Result<()> {
    let insert = matches!(write, query::BoundWrite::Insert(_));
    let check = |assignment: &mut query::Assignment| -> error::Result<()> {
        if !matches!(assignment.value, query::AssignmentValue::Default) {
            let slot = table.columns.iter().position(|c| c.id == assignment.column.0)
                .ok_or_else(sql_error::invalid_row)?;
            if let ColumnDefault::Identity { always } = table.columns[slot].default {
                match overriding {
                    Some(parser::IdentityOverride::User) => {
                        assignment.value = query::AssignmentValue::Default;
                        return Ok(());
                    }
                    Some(parser::IdentityOverride::System) => return Ok(()),
                    None if !always => return Ok(()),
                    None => {}
                }
                let column = table.catalog.columns.iter().find(|c| c.id == assignment.column.0)
                    .ok_or_else(sql_error::invalid_row)?;
                let name = String::from_utf8_lossy(&column.name);
                let message = if insert {
                    format!(r#"cannot insert a non-DEFAULT value into column "{name}""#)
                } else {
                    format!(r#"column "{name}" can only be updated to DEFAULT"#)
                };
                let mut report = sql_error::Diagnostic::error(sql_error::SqlState::GENERATED_ALWAYS, message);
                report.detail = Some(format!(r#"Column "{name}" is an identity column defined as GENERATED ALWAYS."#));
                if insert {
                    report.hint = Some("Use OVERRIDING SYSTEM VALUE to override.".into());
                }
                return Err(report.into());
            }
        }
        Ok(())
    };
    match write {
        query::BoundWrite::Insert(rows) => rows.iter_mut().flatten().try_for_each(check),
        query::BoundWrite::Update { assignments, .. } => assignments.iter_mut().try_for_each(check),
        query::BoundWrite::Delete { .. } => Ok(()),
    }
}

impl<T> CompiledWrite<T> {
    /// PostgreSQL counts rows matched by UPDATE even when no value changed.
    pub(crate) fn affected(&self, (matched, changed): (u64, u64)) -> u64 {
        match self.kind {
            WriteKind::Update => matched,
            WriteKind::Insert | WriteKind::Delete => changed,
        }
    }

    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count).map(|slot| self.parameter_types.get(&slot).cloned()).collect()
    }

    pub fn execute(
        &self, writer: &mut crate::rows::Writer<'_>, storage: &catalog::Relation, parameters: &[values::ScalarValue],
        eval: scalar::EvalContext<'_>, control: executor::ExecContext<'_>,
        output: Option<RowOutput<'_>>,
    ) -> error::Result<(u64, u64)> {
        let mut rows = writer.statement(&self.checks, eval, output);
        rows.current_row = self.current_row.as_ref();
        executor::execute_write(&self.operation, parameters, &mut rows, storage, eval, control)
    }
}
