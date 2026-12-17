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

use query::BoundWrite;
use crate::type_rules::bind_assignment;
use crate::{
    BoundInsertSource, Predicate, BoundStatement, CatalogSnapshot, InsertRow, ParameterFacts,
    StatementContext,
};

pub enum WriteKind {
    Insert,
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
        NodeKind::Insert => (node.plain_insert_target()?.0, WriteKind::Insert, false),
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

impl crate::BoundInsert<'_> {
    /// Apply assignment coercions to the source slots after SELECT planning.
    pub fn bind_outputs(
        self, catalog: &impl CatalogSnapshot, outputs: &[sql_types::ColumnDesc],
    ) -> error::Result<Vec<query::Assignment>> {
        if outputs.len() > self.columns.len() || (self.explicit_columns && outputs.len() != self.columns.len()) {
            return Err(crate::diagnostic::insert_width(self.columns.len(), outputs.len()));
        }
        self.columns.into_iter().zip(outputs).enumerate().map(|(index, (column, output))| {
            let input = query::Expr::InsertSelectColumn {
                index, return_type: Some(output.sql_type.clone()), nullable: output.nullable,
                display_width: catalog_types::ColumnWidth::Default, inserted_value: false,
            };
            bind_assignment(catalog, query::CatalogColumnId(column.id), column.column_type.sql_type,
                query::AssignmentValue::Scalar(input))
        }).collect()
    }
}

impl WriteTarget<'_> {
    pub fn bind_insert_select<'sql, C: CatalogSnapshot + ParameterFacts>(
        &self,
        node: &'sql Node,
        sql: &'sql [u8],
        context: StatementContext<'sql>,
        catalog: &C,
    ) -> error::Result<crate::BoundInsert<'sql>> {
        let Some(BoundStatement::Insert(insert)) = crate::bind_statement(node, sql, context, catalog)
            .map_err(crate::namespace::finish_lookup)?
        else {
            return Err(sql_error::unsupported());
        };
        if insert.duplicate_update.is_some() || insert.source.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(insert)
    }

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

    fn finish(&self, bound: Option<BoundStatement<'_>>, catalog: &impl CatalogSnapshot) -> error::Result<Option<BoundWrite>> {
        let Some(bound) = bound else { return Ok(None) };
        let filter = |filter: Option<Vec<Predicate>>| match filter {
            Some(filter) => Some(filter),
            None if self.has_filter => None,
            None => Some(Vec::new()),
        };
        Ok(Some(match bound {
            BoundStatement::Insert(insert) if insert.duplicate_update.is_none() => {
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
                    let mut row = Vec::with_capacity(assignments.len());
                    for (column, value) in insert.columns.iter().zip(assignments) {
                        row.push(bind_assignment(
                            catalog, crate::CatalogColumnId(column.id),
                            column.column_type.sql_type.clone(), value,
                        )?);
                    }
                    rows.push(row);
                }
                BoundWrite::Insert(rows)
            }
            BoundStatement::Update(update) => {
                let Some(filter) = filter(update.filter?) else {
                    return Ok(None);
                };
                let mut assignments = Vec::with_capacity(update.assignments.len());
                for assignment in update.assignments {
                    let Some(id) = assignment.target.catalog_id() else {return Ok(None)};
                    assignments.push(bind_assignment(
                        catalog, id, assignment.target.column_type.sql_type, assignment.value,
                    )?);
                }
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
