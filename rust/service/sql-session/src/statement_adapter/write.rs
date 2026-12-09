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

//! Adapt authorized session catalog and transaction handles for SQL mutations.

use std::sync::Arc;

use catalog_metadata::integer_defaults::{decode_integer, IntegerDefault};
use scalar::Value;
use sql_engine::{ColumnDefault, WriteKind, WriteSource, WriteTable};
use sql_types::{CollationCoercibility, IntegerType, SqlType};
use crate::native_bridge::ffi::NativeStorageColumn;

use crate::native_catalog::{Access, Session, Table};
use super::{columns::catalog_column, StatementError};
use crate::native_transaction::{ExecutionError, Statement};

pub(crate) type CompiledWrite = sql_engine::CompiledWrite<Table>;

fn access(kind: &WriteKind) -> Access {
    match kind {
        WriteKind::Insert => Access::Insert,
        WriteKind::Update => Access::Update,
        WriteKind::Delete => Access::Delete,
    }
}

pub(crate) fn bind(session: &Session, statement: WriteSource<'_>, parameters: bool) -> Result<CompiledWrite, StatementError> {
    sql_engine::prepare_write(statement, parameters, |source, kind| {
        let mut catalog = session.catalog().map_err(StatementError::Catalog)?;
        let table = catalog.resolve(
            source.database, source.name, access(kind),
        ).map_err(StatementError::Catalog)?;
        let mut columns = catalog.columns(&table).map_err(StatementError::Catalog)?;
        columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
        let (mut bound_columns, columns): (Vec<_>, Vec<_>) = columns.iter().map(|column| {
            let bound = catalog_column(column)?;
            let ty = bound.ty.sql_type(CollationCoercibility::Implicit).ok_or(StatementError::Unsupported)?;
            let write = sql_engine::WriteColumn {
                id: bound.id, ty, default: column_default(ty, &column.storage),
            };
            Ok((bound, write))
        }).collect::<Result<Vec<_>, StatementError>>()?.into_iter().unzip();
        bound_columns.sort_by_key(|column| column.id);
        let (database, name) = table.names();
        let database = database.to_vec();
        let name = name.to_vec();
        let metadata = catalog_metadata::Table {
            id: table.id(), version: table.version(), has_triggers: false, columns: bound_columns,
        };
        Ok(WriteTable { handle: table, catalog: metadata, database, name, columns })
    })
}

fn column_default(ty: SqlType, storage: &NativeStorageColumn) -> ColumnDefault {
    if !storage.has_current_default {
        return ColumnDefault::Absent;
    }
    if storage.current_default_is_expression {
        return ColumnDefault::Unsupported;
    }
    if let SqlType::Integer(IntegerType::Signed(width)) = ty {
        if let Ok(IntegerDefault::Signed(value)) =
            decode_integer(IntegerType::Signed(width), &storage.current_default)
        {
            return ColumnDefault::Constant(Value::Signed(value));
        }
    }
    if let SqlType::Char(ty) | SqlType::Varchar(ty) = ty {
        if std::str::from_utf8(&storage.current_default).is_ok() {
            return ColumnDefault::Constant(Value::Text(Arc::from(storage.current_default.as_slice()), ty.text));
        }
    }
    ColumnDefault::Unsupported
}

pub(crate) fn execute(
    plan: &CompiledWrite, statement: &mut Statement<'_, '_>, parameters: &[Value],
    eval: scalar::EvalContext<'_>, control: executor::ReadControl<'_>,
) -> Result<(u64, u64, u64), ExecutionError> {
    let storage = statement.prepare_storage(&plan.table, access(&plan.kind))?;
    let mut writer = crate::native_transaction::writer::WriteStatement {
        statement,
        generate_ids: matches!(plan.kind, WriteKind::Insert),
        first_insert_id: 0,
    };
    let (matched, changed) = plan.execute(&mut writer, &storage, parameters, eval, control)?;
    Ok((matched, changed, writer.first_insert_id))
}
