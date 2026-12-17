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

use super::{conditional, Ddl, Session, TxFailure};
use crate::ddl::{CreateIndex, CreateTable};
use row_store::RowCodec;
use catalog_types::native_table::VersionedColumns;

impl Session {
    pub(super) fn create_table(
        &self,
        ddl: Ddl<'_>,
        tx: &engine::Transaction,
        table: CreateTable<'_>,
    ) -> error::Result<()> {
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot)
            .with_search_path(crate::session::environment::search_path(&self.state));
        let name = resolver.creation_target(crate::rows::table_name(table.target)?)?;
        // Only the creation namespace matters. Concurrent creators arbitrate
        // through unique catalog keys.
        if table.if_not_exists && resolver.relation(name)?.is_some() {
            return Ok(());
        }
        table.resolve_types(resolver)?;
        let mut columns = table.bind_elements()?;
        if columns.columns.iter().all(|c| c.key_position == 0) {
            columns
                .columns
                .insert(0, catalog_types::native_table::row_id());
        }
        RowCodec::validate_layout(&columns.columns)?;
        let schema = VersionedColumns::initial(columns.columns);
        let definition = catalog::TableDefinition {
            schema: &schema,
            primary_name: columns.primary_name.as_deref(),
            indexes: &columns.indexes,
            not_null: &columns.not_null,
        };
        conditional(
            ddl.create_table(name, definition),
            table.if_not_exists,
            |e| matches!(e, catalog::Error::TableExists),
        )
    }

    pub(super) fn create_index(
        &self,
        ddl: Ddl<'_>,
        index: CreateIndex<'_>,
        kind: ::ddl::IndexKind,
    ) -> error::Result<()> {
        let access = self.read_access()?;
        let reference = crate::TableReference {
            schema: index.schema,
            name: index.table,
        };
        let table = access.table(reference)?;
        let name = catalog::TableName { schema: &table.schema_name, table: &table.name };
        let result = ddl.create_index(name, table.version(), table.codec(), &index.name, &index.column, kind);
        if index.unique
            && matches!(
                result.as_ref().err().and_then(engine::transaction_failure),
                Some(TxFailure::DuplicateKey { .. })
            )
        {
            return Err(crate::diagnostic::duplicate_index(&table, &index.name));
        }
        conditional(result, index.if_not_exists, |e| {
            matches!(e, catalog::Error::IndexExists)
        })
    }
}
