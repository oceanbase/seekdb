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

use std::collections::BTreeMap;

use binding::{BoundStatement, BoundWriteFrom, StatementContext};
use bound_statement::{Assignment, BoundPredicate, BoundRelation, JoinKind, RelationId, Source};
use catalog_metadata::{RelationLookup, TableName};
use codegen::BoundJoinedTarget;
use physical_plan::write::JoinedWrite;
use sql_types::{CollationCoercibility, SqlType};

use crate::{
    StatementError, TableReference, WriteKind, WriteSource, WriteTable, catalog::Snapshot,
};

pub struct CompiledJoinedWrite<T> {
    pub tables: [T; 2],
    pub kind: WriteKind,
    operation: JoinedWrite,
    parameter_types: BTreeMap<usize, SqlType>,
}

pub fn prepare_joined_write<T, E>(
    database: &[u8],
    write: WriteSource<'_>,
    parameters: bool,
    mut resolve: impl FnMut(TableReference<'_>) -> Result<WriteTable<T>, E>,
) -> Result<CompiledJoinedWrite<T>, StatementError<E>> {
    let mut tables = Vec::new();
    let snapshot = Snapshot::new(
        |name: &TableName<'_>| {
            let table = resolve(TableReference {
                database: Some(name.database),
                name: name.name,
            })?;
            let metadata = table.catalog.clone();
            tables.push(table);
            Ok(RelationLookup::Table(metadata))
        },
        parameters,
    );
    let context = StatementContext {
        query: write.settings.binding(database, false),
        safe_updates: false,
    };
    let bound = binding::bind_statement(write.node, write.source, context, &snapshot)?
        .ok_or(StatementError::Unsupported)?;
    let (kind, from, filter, tail, targets) = match bound {
        BoundStatement::Update(update) => {
            let mut grouped = [Vec::new(), Vec::new()];
            for assignment in update.assignments {
                let column = assignment.target;
                let slot = grouped
                    .get_mut(column.relation.0)
                    .ok_or(StatementError::Unsupported)?;
                if assignment.rejects_generated_write() {
                    return Err(StatementError::Unsupported);
                }
                slot.push(Assignment {
                    column: column.catalog_id().ok_or(StatementError::Unsupported)?,
                    target_type: column
                        .ty
                        .sql_type(CollationCoercibility::Implicit)
                        .ok_or(StatementError::Unsupported)?,
                    value: assignment.value,
                });
            }
            let targets = grouped.map(|assignments| {
                if assignments.is_empty() {
                    BoundJoinedTarget::Keep
                } else {
                    BoundJoinedTarget::Update(assignments)
                }
            });
            (
                WriteKind::Update,
                update.from,
                update.filter?,
                update.tail?,
                targets,
            )
        }
        BoundStatement::Delete(delete) => {
            let mut targets = [BoundJoinedTarget::Keep, BoundJoinedTarget::Keep];
            for id in delete.targets {
                *targets.get_mut(id.0).ok_or(StatementError::Unsupported)? =
                    BoundJoinedTarget::Delete;
            }
            (
                WriteKind::Delete,
                delete.from,
                delete.filter?,
                delete.tail?,
                targets,
            )
        }
        _ => return Err(StatementError::Unsupported),
    };
    // An omitted WHERE binds to an empty list. None signals an unbound predicate.
    let filter = filter.ok_or(StatementError::Unsupported)?;
    if tail.is_some_and(|tail| !tail.order.is_empty() || tail.limit.is_some()) {
        return Err(StatementError::Unsupported);
    }
    let (on, left_join) = join_conditions(&from).ok_or(StatementError::Unsupported)?;
    let [BoundRelation::Table(left), BoundRelation::Table(right)] = from.relations.as_slice()
    else {
        return Err(StatementError::Unsupported);
    };
    if left.id == right.id
        || [left, right].iter().any(|table| {
            table.index_hints.is_some()
                || table.sampling.is_some()
                || table.snapshot.is_some()
                || table.partitions.is_some()
        })
    {
        return Err(StatementError::Unsupported);
    }
    drop(snapshot);
    let mut take = |id| {
        let index = tables
            .iter()
            .position(|table| table.catalog.id == id)
            .ok_or(StatementError::Unsupported)?;
        Ok::<_, StatementError<E>>(tables.swap_remove(index))
    };
    let (left, right) = (take(left.id)?, take(right.id)?);
    let (operation, parameter_types) = codegen::generate_joined_write(
        [&left.columns, &right.columns],
        [&left.fulltext, &right.fulltext],
        on,
        &filter,
        right.primary_key,
        left_join,
        targets,
    )?;
    Ok(CompiledJoinedWrite {
        tables: [left.handle, right.handle],
        kind,
        operation,
        parameter_types,
    })
}

fn join_conditions<'a>(from: &'a BoundWriteFrom<'_>) -> Option<(&'a [BoundPredicate], bool)> {
    if !from.subqueries.is_empty() || !from.common_tables.is_empty() {
        return None;
    }
    let sources = &from.sources;
    match sources.roots.as_slice() {
        [left, right]
            if matches!(sources.get(*left), Some(Source::Table(RelationId(0))))
                && matches!(sources.get(*right), Some(Source::Table(RelationId(1)))) =>
        {
            Some((&[], false))
        }
        [_] => {
            let Source::Join {
                kind,
                left,
                right,
                conditions,
                keys,
            } = sources.single_root()?
            else {
                return None;
            };
            if !keys.is_empty()
                || !matches!(sources.get(*left), Some(Source::Table(RelationId(0))))
                || !matches!(sources.get(*right), Some(Source::Table(RelationId(1))))
            {
                return None;
            }
            match kind {
                JoinKind::Inner | JoinKind::Straight => Some((conditions, false)),
                JoinKind::Left => Some((conditions, true)),
                _ => None,
            }
        }
        _ => None,
    }
}

impl<T> CompiledJoinedWrite<T> {
    pub fn parameter_types(&self, count: usize) -> Vec<Option<SqlType>> {
        (0..count)
            .map(|slot| self.parameter_types.get(&slot).copied())
            .collect()
    }

    pub fn execute<W: executor::StatementWriter>(
        &self,
        writer: &mut W,
        storage: [&W::Storage; 2],
        parameters: &[row_data::Value],
        control: executor::ExecContext<'_>,
    ) -> Result<u64, W::Error> {
        executor::execute_joined_write(&self.operation, parameters, writer, storage, control)
    }
}
