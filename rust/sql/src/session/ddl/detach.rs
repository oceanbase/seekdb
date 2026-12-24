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

//! Concurrent detach spans two session transactions.
use super::{Ddl, Session};
use ::ddl::partition;
use sql_error::{Diagnostic, SqlState};

impl Session {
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
            let ddl = Ddl::in_transaction(
                session.instance.catalog()?,
                writer.engine.catalog_transaction(writer.tx),
            )
            .as_role(catalog::Oid(session.execution_settings().current_role()));
            partition::begin_detach(&ddl, resolver, parent, child)
        })?;
        self.with_statement(true, |session, _, writer, _, _| {
            Ddl::in_transaction(
                session.instance.catalog()?,
                writer.engine.catalog_transaction(writer.tx),
            )
            .as_role(catalog::Oid(session.execution_settings().current_role()))
            .finish_detach(parent_id, child_id)
        })?;
        Ok(crate::session::Reply::Command("ALTER TABLE", None))
    }
}
