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

//! Resolve keys against the new parent, and evaluate bounds exactly once
//! against the locked partition map for CREATE and ATTACH alike.
use super::{Ddl, Session};
use binding::state::Binder;
use catalog::{
    partition::Strategy,
    TableName,
};
use parser::Node;
use sql_error::{Diagnostic, SqlState};

use ::ddl::command::partition;

impl Session {
    pub(super) fn prepare_partition_key<'a>(
        &'a self,
        tx: &'a engine::Transaction,
        name: TableName<'a>,
        unlogged: bool,
        partition: Option<(&'a Node, &'a [Node])>,
    ) -> error::Result<Option<::ddl::PartitionKey<'a>>> {
        let Some((method, keys)) = partition else {
            return Ok(None);
        };
        let strategy = partition::strategy(method, keys, unlogged)?;
        Ok(Some(::ddl::PartitionKey {
            strategy,
            bind: Box::new(move |table| self.partition_keys(tx, name, table, strategy, keys)),
        }))
    }

    fn partition_keys(
        &self,
        tx: &engine::Transaction,
        name: TableName<'_>,
        table: &catalog_types::Table,
        strategy: Strategy,
        keys: &[Node],
    ) -> error::Result<Vec<catalog::partition::Key>> {
        // stage_parent has made the table's named row type visible in this transaction.
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
        let lookup = Binder::simple(resolver);
        let context = self.compile_settings().binding(name.schema.as_bytes(), false);
        partition::keys(resolver, name, table, strategy, keys, |node| {
            binding::bind_row_expression(
                node,
                table.clone(),
                name.table.as_bytes(),
                context,
                &lookup,
                query::RowExpressionKind::PartitionKey,
            )
        })
    }

    pub(super) fn concurrent_detach(
        &mut self,
        parent: crate::TableReference<'_>,
        child: crate::TableReference<'_>,
    ) -> error::Result<crate::session::Reply> {
        if self.active.is_some() {
            return Err(Diagnostic::error(
                SqlState::ACTIVE_SQL_TRANSACTION,
                "ALTER TABLE ... DETACH CONCURRENTLY cannot run inside a transaction block",
            )
            .into());
        }
        // An interruption after this commit leaves a durable pending
        // link. FINALIZE re-enters exactly the same second transaction.
        let (parent_id, child_id) = self.with_statement(true, |session, access, writer, _, _| {
            let resolver = access.resolver()?;
            let ddl =
                Ddl::in_transaction(session.instance.catalog()?, writer.engine.catalog_transaction(writer.tx))
                    .as_role(catalog::Oid(session.execution_settings().current_role()));
            partition::begin_detach(&ddl, resolver, parent, child)
        })?;
        self.with_statement(true, |session, _, writer, _, _| {
            Ddl::in_transaction(session.instance.catalog()?, writer.engine.catalog_transaction(writer.tx))
                .as_role(catalog::Oid(session.execution_settings().current_role()))
                .finish_detach(parent_id, child_id)
        })?;
        Ok(crate::session::Reply::Command("ALTER TABLE", None))
    }
}
