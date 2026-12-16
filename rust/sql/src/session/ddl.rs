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

use super::Session;
use crate::rows::table_name;
use crate::{DdlStatement, TransactionCommand};
type Ddl<'a> = ::ddl::Ddl<engine::CatalogTransaction<'a>>;
use error::transaction::Failure as TxFailure;

#[cfg(test)]
use catalog_types::native_table::VersionedColumns;

mod column_changes;
mod create;
#[cfg(test)]
mod tests;
mod view;

/// `IF [NOT] EXISTS` suppresses only the expected object error, never
/// storage, permission or constraint failures from the same operation.
fn conditional<T>(
    result: error::Result<T>,
    enabled: bool,
    expected: impl FnOnce(&catalog::Error) -> bool,
) -> error::Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(error) if enabled && error.downcast_ref().is_some_and(expected) => Ok(()),
        Err(error) => Err(error),
    }
}

impl Session {
    pub(super) fn ddl<'s>(
        &mut self,
        command: DdlStatement<'s>,
        parsed: &'s crate::ParsedStatement<'_>,
    ) -> error::Result<&'static str> {
        let database_command = matches!(
            command,
            DdlStatement::CreateDatabase { .. } | DdlStatement::DropDatabase { .. }
        );
        if database_command && self.active.is_some() {
            return Err(error::Error::from(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                "transaction is in progress",
            )));
        }
        let directory = self.instance.directory.clone();
        let _dropping = if let DdlStatement::DropDatabase { name, .. } = &command {
            Some(directory.start_drop(name).ok_or_else(|| {
                error::Error::from(sql_error::Diagnostic::error(
                    sql_error::SqlState::OBJECT_IN_USE,
                    "database is being accessed by other users",
                ))
            })?)
        } else {
            None
        };
        let implicit = self.active.is_none() && (self.autocommit() || database_command);
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(false)?);
        }
        let mut result = self.stage_ddl(command);
        // A concurrent rename or rewrite can win while binding waits.
        // Ddl::execute unwinds that attempt to its statement savepoint.
        // Rebind from the original syntax, never the displaced descriptor.
        for _ in 0..8 {
            if result.as_ref().err().and_then(engine::transaction_failure)
                != Some(TxFailure::StaleSchema)
            {
                break;
            }
            result = match parsed.classify() {
                Ok(crate::Statement::Ddl(retry)) => self.stage_ddl(retry),
                Ok(_) => Err(sql_error::invalid_row()),
                Err(error) => Err(error),
            };
        }
        if implicit {
            self.transaction(if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            })?;
        }
        result.map_err(|error| match error.downcast::<crate::ddl::MissingType>() {
            Ok(missing) => {
                let mut diagnostic = sql_error::Diagnostic::error(
                    sql_error::SqlState::UNDEFINED_OBJECT,
                    missing.to_string(),
                );
                diagnostic.position = parsed.position(missing.offset);
                diagnostic.into()
            }
            Err(error) => error,
        })
    }

    fn stage_ddl(&self, command: DdlStatement<'_>) -> error::Result<&'static str> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        if tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        let ddl = Ddl::in_transaction(self.instance.catalog()?.database_oid(), self.instance.engine().catalog_transaction(tx));
        use DdlStatement::*;
        let tag = match command {
            CreateDatabase {
                name,
                if_not_exists,
            } => {
                conditional(ddl.create_database(name), if_not_exists, |e| {
                    matches!(e, catalog::Error::DatabaseExists)
                })?;
                "CREATE DATABASE"
            }
            DropDatabase { name, if_exists } => {
                if name == catalog::DEFAULT_DATABASE {
                    return Err(sql_error::unsupported());
                }
                conditional(ddl.drop_database(name), if_exists, |e| {
                    matches!(e, catalog::Error::DatabaseNotFound)
                })?;
                "DROP DATABASE"
            }
            CreateSchema { name, if_absent } => {
                ddl.create_schema(name, if_absent)?;
                "CREATE SCHEMA"
            }
            RenameSchema { name, dest } => {
                ddl.rename_schema(name, dest)?;
                "ALTER SCHEMA"
            }
            DropSchema {
                names,
                behavior,
                if_exists,
            } => {
                ddl.drop_schemas(names, behavior, if_exists)?;
                "DROP SCHEMA"
            }
            CreateView {
                target,
                columns,
                query,
            } => {
                self.create_view(ddl, target, columns, query)?;
                "CREATE VIEW"
            }
            CreateTable(table) => {
                self.create_table(ddl, tx, table)?;
                "CREATE TABLE"
            }
            TruncateTable(table) => {
                ddl.truncate_table(self.existing_name(table)?)?;
                "TRUNCATE TABLE"
            }
            RenameTable { from, to } => {
                let from = self.existing_name(from)?;
                let to = catalog::TableName {
                    schema: from.schema,
                    ..table_name(to)?
                };
                ddl.rename_table(from, to)?;
                "ALTER TABLE"
            }
            AlterColumn { table, change } => {
                self.alter_column(ddl, table, change)?;
                "ALTER TABLE"
            }
            DropConstraint {
                table,
                name,
                behavior,
            } => {
                ddl.drop_constraint(self.existing_name(table)?, name, behavior)?;
                "ALTER TABLE"
            }
            AddUnique { index, generated } => {
                self.create_index(ddl, index, ::ddl::IndexKind::UniqueConstraint { generated })?;
                "ALTER TABLE"
            }
            CreateIndex(index) => {
                let kind = if index.unique {
                    ::ddl::IndexKind::Unique
                } else {
                    ::ddl::IndexKind::Ordinary
                };
                self.create_index(ddl, index, kind)?;
                "CREATE INDEX"
            }
            DropIndex { table, name } => {
                ddl.drop_index(self.existing_name(table)?, name)?;
                "DROP INDEX"
            }
            DropRelations {
                relations,
                kind,
                if_exists,
                behavior,
            } => {
                use crate::ddl::DropKind;
                let mut names = Vec::with_capacity(relations.len());
                for relation in relations {
                    match self.existing_name(relation) {
                        Err(e)
                            if matches!(e.downcast_ref(), Some(catalog::Error::TableNotFound)) =>
                        {
                            if if_exists {
                                continue;
                            }
                            if matches!(kind, DropKind::Index) {
                                return Err(catalog::Error::IndexNotFound.into());
                            }
                            return Err(e);
                        }
                        name => names.push(name?),
                    }
                }
                match kind {
                    DropKind::View => {
                        ddl.drop_views(names, if_exists, behavior)?;
                        "DROP VIEW"
                    }
                    DropKind::Table => {
                        ddl.drop_tables(names, if_exists, behavior)?;
                        "DROP TABLE"
                    }
                    DropKind::Index => {
                        ddl.drop_indexes(names, if_exists, behavior)?;
                        "DROP INDEX"
                    }
                }
            }
        };
        Ok(tag)
    }
}
