// Copyright (c) 2025 OceanBase.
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

use super::{collect_partition_children, parse, DdlStatement, QueryError, Session, Statement};
use native_catalog::{relation::DefinitionKind, TableName};
use crate::compiler::CreateTable;

impl Session {
    // The persisted physical schema uses base types. Preserve the declared
    // schema for type dependencies, replacing only parsed type-name spans.
    pub(super) fn resolve_domain_types(
        &self,
        table: &CreateTable<'_>,
        source: &[u8],
    ) -> Result<Option<Vec<u8>>, QueryError> {
        let mut types = table.named_types().peekable();
        if types.peek().is_none() {
            return Ok(None);
        }
        let access = self.read_access(self.database.as_bytes())?;
        let mut output = Vec::new();
        let mut offset = 0;
        for ty in types {
            let name = TableName {
                database: &self.database,
                table: std::str::from_utf8(ty.as_text()).map_err(|_| QueryError::Syntax)?,
            };
            if let Some(base) = self
                .instance
                .find_definition(DefinitionKind::Domain, &access.snapshot, name)
                .map_err(QueryError::catalog)?
            {
                let span = ty.span();
                output.extend_from_slice(source.get(offset..span.start).ok_or(QueryError::InvalidRow)?);
                output.extend_from_slice(&base);
                offset = span.end;
            }
        }
        if offset == 0 {
            return Ok(None);
        }
        output.extend_from_slice(source.get(offset..).ok_or(QueryError::InvalidRow)?);
        Ok(Some(output))
    }

    pub(super) fn change_domain(
        &mut self,
        name: &[u8],
        base: Option<&[u8]>,
        cascade: bool,
    ) -> Result<(), QueryError> {
        let domain = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
        let mut notices = Vec::new();
        self.with_schema_change(|session, tx| {
            let name = TableName {
                database: &session.database,
                table: domain,
            };
            if base.is_none() {
                let snapshot = session
                    .instance
                    .engine()
                    .snapshot(Some(tx))
                    .map_err(QueryError::Transaction)?;
                let tables = session
                    .instance
                    .list_tables(&snapshot, name.database)
                    .map_err(QueryError::catalog)?;
                let mut drop = Vec::new();
                for catalog in &tables {
                    let Some(source) = &catalog.table.postgres_definition else {
                        continue;
                    };
                    let Ok(parsed) = parse(source, session.compile_settings()) else {
                        continue;
                    };
                    let Ok(Statement::Ddl {
                        command: DdlStatement::CreateTable(table),
                        ..
                    }) = parsed.classify::<QueryError>()
                    else {
                        continue;
                    };
                    if !table.named_types().any(|ty| ty.as_text() == domain.as_bytes()) {
                        continue;
                    }
                    if !cascade {
                        return Err(QueryError::semantic(
                            "2BP01",
                            format!("cannot drop type {domain} because other objects depend on it"),
                        )
                        .detailed(format!("table {} depends on type {domain}", catalog.name))
                        .hinted("Use DROP ... CASCADE to drop the dependent objects too."));
                    }
                    notices.push(format!("drop cascades to table {}", catalog.name));
                    collect_partition_children(&tables, &catalog.name, &mut drop);
                    drop.push(catalog.name.clone());
                }
                for table in drop {
                    session
                        .instance
                        .drop_table_in(
                            tx,
                            TableName {
                                database: name.database,
                                table: &table,
                            },
                        )
                        .map_err(QueryError::catalog)?;
                }
            }
            session
                .instance
                .change_definition(DefinitionKind::Domain, tx, name, base, false)
                .map_err(|error| match error {
                    native_catalog::Error::TableNotFound => {
                        QueryError::semantic("42704", format!("type {domain:?} does not exist"))
                    }
                    native_catalog::Error::TableExists => {
                        QueryError::semantic("42710", format!("type {domain:?} already exists"))
                    }
                    other => QueryError::catalog(other),
                })
        })?;
        self.notices.extend(notices);
        Ok(())
    }
}
