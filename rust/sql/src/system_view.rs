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

use crate::SelectColumn;
use catalog::SystemView;
use catalog_types::{Column, ColumnType, ColumnVisibility};
use row_data::{ColumnDesc, RowLayout, Value};
use sql_types::postgres::Builtin;
use sql_types::{column::ScalarType, CollationCoercibility, SqlType};
use variables::instance::Configuration;

/// Store connection identity only. Activity flags are updated without taking
/// the registry lock, and the registry never holds a database admission guard.
#[derive(Default)]
pub(crate) struct Backends(std::sync::Mutex<std::collections::BTreeMap<i32, Backend>>);

struct Backend {
    database: (sql_types::postgres::Oid, String),
    user: (sql_types::postgres::Oid, String),
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Backends {
    pub(crate) fn register(
        &self,
        pid: i32,
        connection: &catalog::Connection,
        user: &str,
        active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        // The server currently authenticates only the bootstrap role.
        self.0.lock().unwrap().insert(pid, Backend {
            database: (connection.catalog().database_oid(), connection.name().to_owned()),
            user: (sql_types::postgres::Oid(10), user.to_owned()),
            active,
        });
    }

    pub(crate) fn remove(&self, pid: i32) {
        self.0.lock().unwrap().remove(&pid);
    }

    pub(crate) fn rows(&self) -> Vec<Vec<Value>> {
        self.0.lock().unwrap().iter().map(|(&pid, backend)| {
            let active = backend.active.load(std::sync::atomic::Ordering::Relaxed);
            vec![
                Value::Signed(backend.database.0.into()), text(&backend.database.1),
                Value::Signed(pid.into()), Value::Signed(backend.user.0.into()), text(&backend.user.1),
                text(if active { "active" } else { "idle" }), text("client backend"),
            ]
        }).collect()
    }
}

pub(crate) fn columns(view: SystemView) -> Vec<Column> {
    view.fields()
        .iter()
        .enumerate()
        .map(|(slot, &(name, builtin, nullable))| {
            let mut ty = text_type(nullable);
            if let SqlType::Integer(kind) = builtin.value_type() {
                ty.scalar = ScalarType::Integer(kind);
            }
            Column {
                id: slot as u64 + 1,
                logical_type: Some(builtin.type_ref()),
                name: name.as_bytes().to_vec(),
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                ty,
            }
        })
        .collect()
}

pub(crate) fn layout(view: SystemView) -> RowLayout {
    RowLayout::new(
        view.fields()
            .iter()
            .map(|&(_, ty, nullable)| ColumnDesc {
                ty: ty.value_type(),
                nullable,
            })
            .collect(),
    )
}

fn text_type(nullable: bool) -> ColumnType {
    ColumnType {
        scalar: ScalarType::Varchar,
        nullable,
        precision: 0,
        scale: 0,
        length: 256,
        length_in_characters: true,
        collation: 45,
    }
}

pub(crate) fn text(value: impl AsRef<[u8]>) -> Value {
    let SqlType::Varchar(kind) = text_type(false)
        .sql_type(CollationCoercibility::Implicit)
        .unwrap()
    else {
        unreachable!();
    };
    Value::Text(value.as_ref().into(), kind.text)
}

pub(crate) fn column(name: &[u8], ty: Builtin) -> SelectColumn {
    SelectColumn {
        logical_type: Some(ty.type_ref()),
        display_length: None,
        computed: true,
        primary_key: false,
        descriptor: ColumnDesc {
            ty: ty.value_type(),
            nullable: false,
        },
        schema: Vec::new(),
        table: Vec::new(),
        original_table: Vec::new(),
        name: name.to_vec(),
        original_name: Vec::new(),
    }
}

pub(crate) fn file_settings(config: &dyn Configuration) -> error::Result<Vec<Vec<Value>>> {
    let (path, entries) = config.file_settings()?;
    let path = path.to_string_lossy();
    Ok(entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            vec![
                text(path.as_bytes()),
                Value::Signed(entry.line as i64),
                Value::Signed(index as i64 + 1),
                text(entry.name),
                entry.setting.map_or(Value::Null, text),
                Value::Signed(i64::from(entry.applied)),
                entry.error.map_or(Value::Null, text),
            ]
        })
        .collect())
}

pub(crate) fn definition(
    access: &crate::rows::Access<'_>,
    key: &Value,
    pretty: bool,
) -> Result<Value, scalar::Error> {
    let resolver = access.resolver().map_err(|_| scalar::Error::InvalidRow)?;
    let oid = match key {
        Value::Signed(id) => {
            catalog_types::Oid::try_from(*id).map_err(|_| scalar::Error::InvalidRow)?
        }
        Value::Unsigned(id) => {
            catalog_types::Oid((*id).try_into().map_err(|_| scalar::Error::InvalidRow)?)
        }
        Value::Text(bytes, _) => {
            let (schema, table) = parser::postgres_object_name(
                std::str::from_utf8(bytes).map_err(|_| scalar::Error::InvalidText)?,
            )
            .ok_or(scalar::Error::InvalidText)?;
            let name = catalog::TableName {
                schema: schema.as_deref().unwrap_or(""),
                table: &table,
            };
            let Some(relation) = resolver
                .relation(name)
                .map_err(|_| scalar::Error::InvalidRow)?
            else {
                return Ok(Value::Null);
            };
            relation.oid()
        }
        _ => return Err(scalar::Error::TypeMismatch),
    };
    Ok(resolver
        .view_sql(oid, pretty)
        .map_err(|_| scalar::Error::InvalidRow)?
        .map_or(Value::Null, text))
}
