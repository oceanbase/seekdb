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

use crate::{
    BindError, BoundInsertSource, BoundStatement, CatalogSnapshot, InsertRow, ParameterFacts,
    BoundPredicate, StatementContext,
};
use crate::type_rules::bind_assignment;
use bound_statement::{BoundWrite, DuplicateAction};

pub enum WriteKind {
    Insert,
    Replace,
    Update,
    Delete,
}

pub struct WriteTarget<'sql> {
    pub source: NamedTable<'sql>,
    pub kind: WriteKind,
    has_filter: bool,
}

pub fn write_target(node: &Node) -> Option<WriteTarget<'_>> {
    let (source, kind, has_filter) = match node.kind() {
        NodeKind::Insert => {
            let (table, replace) = node.native_values_target()?;
            (table, if replace { WriteKind::Replace } else { WriteKind::Insert }, false)
        }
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
    })
}

impl WriteTarget<'_> {
    pub fn bind<'sql, C: CatalogSnapshot + ParameterFacts>(
        &self,
        node: &'sql Node,
        sql: &'sql [u8],
        context: StatementContext<'sql>,
        catalog: &C,
    ) -> Result<Option<BoundWrite>, BindError<C::Error>> {
        let Some(bound) = crate::bind_statement(node, sql, context, catalog)? else {
            return Ok(None);
        };
        let filter = |filter: Option<Vec<BoundPredicate>>| match filter {
            Some(filter) => Some(filter),
            None if self.has_filter => None,
            None => Some(Vec::new()),
        };
        Ok(Some(match bound {
            BoundStatement::Insert(insert) => {
                let Some(BoundInsertSource::Rows(input)) = insert.source else {
                    return Ok(None);
                };
                if input
                    .column_order
                    .iter()
                    .copied()
                    .ne(0..insert.columns.len())
                {
                    return Ok(None);
                }
                let mut rows = Vec::with_capacity(input.rows.len());
                for values in input.rows {
                    let assignments = match values {
                        InsertRow::Values(assignments) => assignments,
                        InsertRow::Defaults => Vec::new(),
                        InsertRow::Error { error, .. } => return Err(error),
                    };
                    let Some(row) = insert.columns.iter().zip(assignments)
                        .map(|(column, value)| bind_assignment(crate::CatalogColumnId(column.id), column.ty, value))
                        .collect::<Option<Vec<_>>>()
                    else {
                        return Ok(None);
                    };
                    rows.push(row);
                }
                let Some(duplicate) = bind_duplicate_action(node, insert.duplicate_update, matches!(self.kind, WriteKind::Replace))? else {
                    return Ok(None);
                };
                BoundWrite::Insert { rows, duplicate }
            }
            BoundStatement::Update(update) => {
                let Some(filter) = filter(update.filter?) else {
                    return Ok(None);
                };
                let Some(assignments) = update.assignments.into_iter()
                    .map(|assignment| bind_assignment(
                        assignment.target.catalog_id()?, assignment.target.ty, assignment.value,
                    ))
                    .collect::<Option<Vec<_>>>()
                else {
                    return Ok(None);
                };
                BoundWrite::Update {
                    filter,
                    assignments,
                }
            }
            BoundStatement::Delete(delete) => {
                let Some(filter) = filter(delete.filter?) else {
                    return Ok(None);
                };
                BoundWrite::Delete { filter }
            }
            _ => return Ok(None),
        }))
    }
}

pub fn bind_insert_select_duplicate<'sql, C: CatalogSnapshot + ParameterFacts>(
    node: &'sql Node, sql: &'sql [u8], context: StatementContext<'sql>, catalog: &C, replace: bool,
) -> Result<Option<DuplicateAction>, BindError<C::Error>> {
    if node.insert_duplicate_assignments().is_none() {
        return bind_duplicate_action(node, None, replace);
    }
    let Some(insert) = crate::insert::bind_insert(node, sql, context.query, catalog)? else {
        return Ok(None);
    };
    bind_duplicate_action(node, insert.duplicate_update, replace)
}

fn bind_duplicate_action<E>(
    node: &Node, update: Option<crate::InsertAssignments<E>>, replace: bool,
) -> Result<Option<DuplicateAction>, BindError<E>> {
    if let Some(update) = update {
        if let Some(error) = update.error {
            return Err(error);
        }
        let assignments = update.assignments.into_iter().map(|assignment| {
            bind_assignment(assignment.target.catalog_id()?, assignment.target.ty, assignment.value)
        }).collect::<Option<Vec<_>>>();
        return Ok(assignments.map(DuplicateAction::Update));
    }
    if node.insert_duplicate_assignments().is_some() {
        return Ok(None);
    }
    Ok(Some(if replace { DuplicateAction::Replace } else { DuplicateAction::Error }))
}
