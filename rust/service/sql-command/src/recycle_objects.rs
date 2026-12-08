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

use crate::table_copy::TableName;
use sql_parser::{Node, RecycleObjectSyntax, TableNameSyntax};

#[derive(Clone, Copy)]
pub enum RecycledType {
    Table,
    Index,
}

pub struct ResolvedRecycleName {
    pub name: TableName,
    pub reserved_database: bool,
}

pub struct RecycleBatch {
    pub cutoff_us: i64,
    pub size: i64,
}

pub trait RecycleCatalog {
    type Error;

    fn resolve_name(
        &mut self,
        syntax: TableNameSyntax<'_>,
        allow_missing_database: bool,
    ) -> Result<ResolvedRecycleName, Self::Error>;
    fn current_database(&self) -> Box<[u8]>;
    fn database_id(&mut self, name: &[u8]) -> Result<u64, Self::Error>;
    fn recycled_index_id(&mut self, name: &[u8]) -> Option<u64>;
    fn purge_batch(&self) -> RecycleBatch;
}

pub enum BindError<E> {
    Catalog(E),
    ProtectedRestoreDestination,
    NoCurrentDatabase,
    DifferentDatabase(RecycledType),
    EmptyPurgeName,
}

pub enum RecycleCommand {
    Restore {
        from: TableName,
        to: Option<TableName>,
    },
    Purge {
        name: Box<[u8]>,
        database_id: u64,
        object: PurgeObject,
    },
    PurgeAll(RecycleBatch),
}

pub enum PurgeObject {
    Table,
    Index(Option<u64>),
}

pub trait RecycleService {
    type Error;

    fn restore(&mut self, from: &TableName, to: Option<&TableName>) -> Result<(), Self::Error>;
    fn purge_table(&mut self, name: &[u8], database_id: u64) -> Result<(), Self::Error>;
    fn purge_index(
        &mut self,
        name: &[u8],
        database_id: u64,
        index_id: Option<u64>,
    ) -> Result<(), Self::Error>;

    /// Check the business service's time estimate without taking the write lock.
    fn has_purge_work(&mut self, batch: &RecycleBatch) -> Result<bool, Self::Error>;
    /// Purge at most one batch. Each call releases its catalog write lock.
    fn purge_batch(&mut self, batch: &RecycleBatch) -> Result<i64, Self::Error>;
}

impl RecycleCommand {
    pub fn bind<C: RecycleCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = statement.recycle_object() else {
            return Ok(None);
        };
        let command = match syntax {
            RecycleObjectSyntax::Restore { source, target } => {
                let mut from = catalog
                    .resolve_name(source, true)
                    .map_err(BindError::Catalog)?
                    .name;
                let to = target
                    .map(|target| {
                        let resolved = catalog
                            .resolve_name(target, false)
                            .map_err(BindError::Catalog)?;
                        if resolved.reserved_database {
                            return Err(BindError::ProtectedRestoreDestination);
                        }
                        Ok(resolved.name)
                    })
                    .transpose()?;
                if from.database.is_empty() {
                    from.database = catalog.current_database();
                    if from.database.is_empty() {
                        return Err(BindError::NoCurrentDatabase);
                    }
                }
                Self::Restore { from, to }
            }
            RecycleObjectSyntax::Purge { name, index } => {
                let name = catalog
                    .resolve_name(name, false)
                    .map_err(BindError::Catalog)?
                    .name;
                let kind = if index {
                    RecycledType::Index
                } else {
                    RecycledType::Table
                };
                if catalog.current_database() != name.database {
                    return Err(BindError::DifferentDatabase(kind));
                }
                let database_id = catalog
                    .database_id(&name.database)
                    .map_err(BindError::Catalog)?;
                if name.table.is_empty() {
                    return Err(BindError::EmptyPurgeName);
                }
                let object = if index {
                    PurgeObject::Index(catalog.recycled_index_id(&name.table))
                } else {
                    PurgeObject::Table
                };
                Self::Purge {
                    name: name.table,
                    database_id,
                    object,
                }
            }
            RecycleObjectSyntax::PurgeAll => Self::PurgeAll(catalog.purge_batch()),
        };
        Ok(Some(command))
    }

    pub fn execute<S: RecycleService>(&self, service: &mut S) -> Result<(), S::Error> {
        match self {
            Self::Restore { from, to } => service.restore(from, to.as_ref()),
            Self::Purge {
                name,
                database_id,
                object,
            } => match *object {
                PurgeObject::Table => service.purge_table(name, *database_id),
                PurgeObject::Index(index_id) => service.purge_index(name, *database_id, index_id),
            },
            Self::PurgeAll(batch) => {
                while service.has_purge_work(batch)? {
                    if service.purge_batch(batch)? != batch.size {
                        break;
                    }
                }
                Ok(())
            }
        }
    }
}
