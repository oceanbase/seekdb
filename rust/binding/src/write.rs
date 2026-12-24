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

use parser::{query::NamedTable, Node, NodeKind};

use query::{Assignment, AssignmentValue, BoundWrite, Expr};
use sql_types::postgres::Oid;
use crate::type_rules::bind_assignment;
use crate::{
    Predicate, BoundStatement, CatalogSnapshot, InsertRow, ParameterFacts,
    StatementContext,
};

pub use query::WriteKind;

pub struct WriteTarget<'sql> {
    pub source: NamedTable<'sql>,
    pub kind: WriteKind,
    has_filter: bool,
    on_conflict_do_nothing: bool,
}

pub fn write_target(node: &Node) -> Option<WriteTarget<'_>> {
    let (source, kind, has_filter) = match node.kind() {
        NodeKind::Insert => (node.plain_values_target()?.0, WriteKind::Insert, false),
        NodeKind::Update => {
            let update = node
                .as_update()
                .filter(|update| update.has_only_source_assignments_filter())?;
            let [source] = update.sources() else {
                return None;
            };
            (
                source.as_named_table()?,
                WriteKind::Update,
                update.filter().is_some(),
            )
        }
        NodeKind::Delete => {
            let delete = node.as_delete()?;
            let [source] = delete.sources() else {
                return None;
            };
            if delete.targets().len() != 0
                || delete.order().len() != 0
                || delete.limit().is_some()
                || node.with_clause().definitions().len() != 0
            {
                return None;
            }
            (
                source.as_named_table()?,
                WriteKind::Delete,
                delete.filter().is_some(),
            )
        }
        _ => return None,
    };
    Some(WriteTarget {
        source,
        kind,
        has_filter,
        on_conflict_do_nothing: node.on_conflict_do_nothing(),
    })
}

// One assignment per partially written column. Preserve the order of edits and
// leave whole-column duplicates to the command's own diagnostic.
fn append_assignment(row: &mut Vec<Assignment>, mut item: Assignment) {
    if let AssignmentValue::Partial(edits) = &mut item.value {
        if let Some(prior) = row.iter_mut().find(|a| a.column == item.column) {
            if let AssignmentValue::Partial(previous) = &mut prior.value {
                previous.append(edits);
                return;
            }
        }
    }
    row.push(item);
}

/// A bare scalar in WHERE must be boolean for both stored and direct writes.
pub(super) fn check_where(expr: &Expr) -> error::Result<()> {
    if expr.contains_set_returning_call() {
        return Err(sql_error::unsupported());
    }
    if expr.try_return_type().is_some_and(|ty| ty.oid() == Oid::BOOL) || expr.is_null_literal() {
        return Ok(());
    }
    Err(sql_error::Diagnostic::error(
        sql_error::SqlState::DATATYPE_MISMATCH,
        "argument of WHERE must be type boolean",
    ).into())
}

impl WriteTarget<'_> {
    pub fn bind<'sql, C: CatalogSnapshot + ParameterFacts>(
        &self,
        node: &'sql Node,
        sql: &'sql [u8],
        context: StatementContext<'sql>,
        catalog: &C,
    ) -> error::Result<Option<BoundWrite>> {
        let Some(bound) = crate::bind_statement(node, sql, context, catalog)
            .and_then(|bound| self.finish(bound, catalog))
            .map_err(crate::namespace::finish_lookup)?
        else {
            return Ok(None);
        };
        if let Some(builtins) = catalog.builtins() {
            builtins.parameter_inference().check()?;
        }
        Ok(Some(bound))
    }

    fn finish(
        &self,
        bound: Option<BoundStatement<'_>>,
        catalog: &dyn CatalogSnapshot,
    ) -> error::Result<Option<BoundWrite>> {
        let Some(BoundStatement::Write(bound)) = bound else { return Ok(None) };
        let filter = |filter: Option<Vec<Predicate>>| match filter {
            Some(filter) => Some(filter),
            None if self.has_filter => None,
            None => Some(Vec::new()),
        };
        Ok(Some(match bound {
            crate::Write::Insert(insert) => {
                let Some(input) = insert.source else {
                    return Ok(None);
                };
                let mut rows = Vec::with_capacity(input.rows.len());
                for values in input.rows {
                    let assignments = match values {
                        InsertRow::Values(assignments) => assignments,
                        InsertRow::Defaults => Vec::new(),
                        InsertRow::Error { error, .. } => return Err(error),
                    };
                    let mut row = Vec::with_capacity(assignments.len());
                    for (&position, value) in input.column_order.iter().zip(assignments) {
                        let column = &insert.columns[position];
                        let item=bind_assignment(catalog,crate::CatalogColumnId(column.id),column.column_type.sql_type.clone(),value)?;
                        append_assignment(&mut row, item);
                    }
                    rows.push(row);
                }
                BoundWrite::Insert(query::InsertValues { rows, on_conflict_do_nothing: self.on_conflict_do_nothing })
            }
            crate::Write::Update(update) => {
                let Some(filter) = filter(update.filter?) else {
                    return Ok(None);
                };
                let mut assignments = Vec::with_capacity(update.assignments.len());
                for assignment in update.assignments {
                    let Some(id) = assignment.target.catalog_id() else {return Ok(None)};
                    append_assignment(&mut assignments, bind_assignment(
                        catalog, id, assignment.target.column_type.sql_type, assignment.value,
                    )?);
                }
                BoundWrite::Update(query::UpdateRows {
                    filter,
                    assignments,
                })
            }
            crate::Write::Delete(delete) => {
                let Some(filter) = filter(delete.filter?) else {
                    return Ok(None);
                };
                BoundWrite::Delete(query::DeleteRows { filter })
            }
        }))
    }
}
