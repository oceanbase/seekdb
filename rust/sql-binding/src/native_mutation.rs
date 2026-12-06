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

//! Plan single-table modifications using the common binder and scalar evaluator.

use std::ops::ControlFlow;

use sql_parser::{Node, NodeKind};
use sql_scalar::{NodeId, Program, Truth, Value};
use sql_types::{BinaryStringType, CharacterType, CollationCoercibility, IntegerType, SqlType, TextCollation, TextType};

use crate::native_bridge::ffi::{NativeColumnDefinition, NativeColumnType, NativeMutation};
use crate::native_catalog::{Access, Session, Table};
use crate::native_program::Lowering;
use crate::native_query::{BindingSnapshot, QueryError, binding_column, binding_error, choose_access, scalar_error};
use crate::native_transaction::{ExecutionError, RowSelection, Statement, StorageTable};
use crate::insert::{BoundInsertSource, InsertRow};
use crate::update::AssignmentValue;
use crate::{BoundStatement, Expression, QueryContext, StatementContext};

pub(crate) struct MutationPlan {
    table: Table,
    access: Access,
    program: Program,
    selection: RowSelection,
    condition: Vec<NodeId>,
    mutation: Mutation,
}

struct Assignment {
    slot: usize,
    value: NodeId,
}

enum Mutation {
    Insert { rows: Vec<Vec<Assignment>> },
    Update { assignments: Vec<Assignment> },
    Delete,
}

pub(crate) fn bind(session: &Session, sql: &[u8], node: &Node) -> Result<MutationPlan, QueryError> {
    let (source, access, has_filter) = match node.kind() {
        NodeKind::Insert => (node.plain_values_target().ok_or(QueryError::Unsupported)?.0, Access::Insert, false),
        NodeKind::Update => {
            let update = node.as_update().filter(|update| update.has_only_source_assignments_filter())
                .ok_or(QueryError::Unsupported)?;
            let [source] = update.sources() else { return Err(QueryError::Unsupported); };
            (source.as_named_table().ok_or(QueryError::Unsupported)?, Access::Update, update.filter().is_some())
        }
        NodeKind::Delete => {
            let delete = node.as_delete().ok_or(QueryError::Unsupported)?;
            let [source] = delete.sources() else { return Err(QueryError::Unsupported); };
            if delete.targets().len() != 0 || delete.order().len() != 0 || delete.limit().is_some()
                || node.with_clause().definitions().len() != 0 {
                return Err(QueryError::Unsupported);
            }
            (source.as_named_table().ok_or(QueryError::Unsupported)?, Access::Delete, delete.filter().is_some())
        }
        _ => return Err(QueryError::Unsupported),
    };
    let mut catalog = session.catalog()?;
    let table = catalog.resolve(source.database.map(Node::as_text), source.name.as_text(), access)?;
    let mut columns = catalog.columns(&table)?;
    columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
    let mut binding = columns.iter().map(binding_column).collect::<Result<Vec<_>, _>>()?;
    binding.sort_by_key(|column| column.id);
    let ids = columns.iter().map(|column| column.id as u64).collect::<Vec<_>>();
    let types = columns.iter().map(assignment_type).collect::<Result<Vec<_>, _>>()?;
    let snapshot = BindingSnapshot { table: &table, columns: binding };
    let context = StatementContext {
        query: QueryContext { default_database: table.names().0, ..QueryContext::default() },
        safe_updates: false,
    };
    let bound = crate::bind_statement(node, sql, context, &snapshot)
        .map_err(binding_error)?.ok_or(QueryError::Unsupported)?;
    let mut lowering = Lowering::new(&ids);
    let mut filter = Vec::new();
    let mut select = RowSelection::Full;
    let mutation = match bound {
        BoundStatement::Insert(insert) if insert.duplicate_update.is_none() => {
            let Some(BoundInsertSource::Rows(input)) = insert.source else { return Err(QueryError::Unsupported); };
            if input.column_order.iter().copied().ne(0..insert.columns.len()) {
                return Err(QueryError::Unsupported);
            }
            let mut rows = Vec::with_capacity(input.rows.len());
            for values in input.rows {
                let assignments = match values {
                    InsertRow::Values(assignments) => assignments,
                    InsertRow::Defaults => Vec::new(),
                    InsertRow::Error { error, .. } => return Err(binding_error(error)),
                };
                let values = insert.columns.iter().map(|col| col.id).zip(assignments);
                let mut row = Vec::new();
                for (column, value) in values {
                    row.push(lower_assignment(&mut lowering, &columns, &types, column, value)?);
                }
                if columns.iter().enumerate().any(|(slot, column)| {
                    column.storage.has_current_default && !row.iter().any(|assignment| assignment.slot == slot)
                }) {
                    return Err(QueryError::Unsupported);
                }
                rows.push(row);
            }
            Mutation::Insert { rows }
        }
        BoundStatement::Update(update) => {
            let predicates = predicate_list(update.filter.map_err(binding_error)?, has_filter)?;
            select = choose_access(&predicates, ids.first().copied());
            filter = predicates.iter().map(|p| lowering.predicate(p)).collect::<Result<_, _>>()?;
            let mut seen = std::collections::HashSet::new();
            let mut assignments = Vec::new();
            for assignment in update.assignments {
                let bound = lower_assignment(&mut lowering, &columns, &types, assignment.target.id, assignment.value)?;
                if !seen.insert(bound.slot) {
                    return Err(QueryError::Unsupported);
                }
                assignments.push(bound);
            }
            Mutation::Update { assignments }
        }
        BoundStatement::Delete(delete) => {
            let predicates = predicate_list(delete.filter.map_err(binding_error)?, has_filter)?;
            select = choose_access(&predicates, ids.first().copied());
            filter = predicates.iter().map(|p| lowering.predicate(p)).collect::<Result<_, _>>()?;
            Mutation::Delete
        }
        _ => return Err(QueryError::Unsupported),
    };
    Ok(MutationPlan { table, access, program: lowering.finish()?, selection: select, condition: filter, mutation })
}

fn lower_assignment(
    lowering: &mut Lowering<'_>, columns: &[NativeColumnDefinition], types: &[SqlType], column: u64, value: AssignmentValue,
) -> Result<Assignment, QueryError> {
    let slot = columns.iter().position(|definition| definition.id as u64 == column)
        .ok_or(QueryError::Unsupported)?;
    let expression = match value {
        AssignmentValue::Default if columns[slot].storage.has_current_default => return Err(QueryError::Unsupported),
        AssignmentValue::Default => Expression::Null,
        AssignmentValue::Scalar(expr) => expr,
    };
    let value = lowering.assignment(&expression, types[slot])?;
    Ok(Assignment { slot, value })
}

fn predicate_list(
    filter: Option<Vec<crate::Predicate>>, has_filter: bool,
) -> Result<Vec<crate::Predicate>, QueryError> {
    match filter {
        Some(filter) => Ok(filter),
        None if has_filter => Err(QueryError::Unsupported),
        None => Ok(Vec::new()),
    }
}
fn assignment_type(column: &NativeColumnDefinition) -> Result<SqlType, QueryError> {
    let width = match column.data_type {
        NativeColumnType::Varbinary => return Ok(SqlType::Varbinary(BinaryStringType {
            max_bytes: column.size, coercibility: CollationCoercibility::Implicit,
        })),
        NativeColumnType::Utf8mb4GeneralCi => return Ok(SqlType::Varchar(CharacterType {
            max_chars: column.size,
            text: TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Implicit),
        })),
        kind => kind.signed_width().ok_or(QueryError::Unsupported)?,
    };
    Ok(SqlType::Integer(IntegerType::Signed(width)))
}

impl MutationPlan {
    pub(crate) fn execute(self, statement: &mut Statement<'_, '_>) -> Result<(u64, u64), ExecutionError> {
        let storage = statement.prepare_storage(&self.table, self.access)?;
        let result = self.execute_in(statement, &storage);
        statement.finish_mutation(result)
    }

    fn execute_in(self, statement: &mut Statement<'_, '_>, storage: &StorageTable) -> Result<(u64, u64), ExecutionError> {
        let Self { program, selection, condition, mutation, .. } = self;
        let rows = match mutation {
            Mutation::Insert { rows } => {
                let mut affected = 0;
                for assignments in rows {
                    let mut row = vec![Value::Null; storage.len()];
                    for assignment in assignments {
                        row[assignment.slot] = program.evaluate(assignment.value, &[]).map_err(scalar_error)?;
                    }
                    statement.mutate(storage, NativeMutation::Insert, &[], &row, &[])?;
                    affected += 1;
                }
                return Ok((affected, affected));
            }
            _ => {
                let mut rows = Vec::new();
                statement.visit_storage(storage, selection, |row| {
                    let values = (0..row.len()).map(|index| row.value(index).map(|value| value.into_owned()))
                        .collect::<Result<Vec<_>, _>>()?;
                    for &predicate in &condition {
                        if program.evaluate(predicate, &values).and_then(|value| value.truth()).map_err(scalar_error)? != Truth::True {
                            return Ok(ControlFlow::Continue(()));
                        }
                    }
                    rows.push(values);
                    Ok(ControlFlow::Continue(()))
                })?;
                rows
            }
        };
        let matched = rows.len() as u64;
        let mut changed = 0;
        match mutation {
            Mutation::Delete => {
                for row in rows {
                    statement.mutate(storage, NativeMutation::Delete, &row, &[], &[])?;
                }
                changed = matched;
            }
            Mutation::Update { assignments } => {
                let ids = assignments.iter().map(|assignment| storage.column_id(assignment.slot)).collect::<Vec<_>>();
                for before in rows {
                    let mut after = before.clone();
                    for assignment in &assignments {
                        after[assignment.slot] = program.evaluate(assignment.value, &after).map_err(scalar_error)?;
                    }
                    changed += u64::from(before != after);
                    if before[0] == after[0] {
                        statement.mutate(storage, NativeMutation::Update, &before, &after, &ids)?;
                    } else {
                        statement.mutate(storage, NativeMutation::Delete, &before, &[], &[])?;
                        statement.mutate(storage, NativeMutation::Insert, &[], &after, &[])?;
                    }
                }
            }
            Mutation::Insert { .. } => return Err(ExecutionError::InvalidHandle),
        }
        Ok((matched, changed))
    }
}
