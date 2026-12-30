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

use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use pgwire::api::portal::Format;
use pgwire::api::results::{DescribePortalResponse, FieldInfo};
use pgwire::api::stmt::QueryParser;
use pgwire::api::{ClientInfo, Type};
use pgwire::error::PgWireResult;
use sql::{PreparedStatement, Session};
use sql_error::SqlState;

use super::{errors, types};

pub(super) type Prepared = Arc<PreparedStatement>;

/// Login, Parse, Describe and execution share one SQL session. pgwire can
/// request a parser without retaining COPY state or a cancellation guard.
pub(super) struct ProtocolSession(Mutex<Session>);

impl ProtocolSession {
    pub(super) fn new(session: Session) -> Self {
        Self(Mutex::new(session))
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Session> {
        self.0.lock().expect("SQL session lock poisoned")
    }

    pub(super) fn prepare(
        &self, client: &impl ClientInfo, sql: &str, supplied: &[u32],
    ) -> PgWireResult<Option<Prepared>> {
        let database = client.metadata().get("database").map(String::as_str);
        let mut session = self.lock();
        if client.transaction_status() == pgwire::messages::response::TransactionStatus::Error {
            session.check_transaction_exit(sql.as_bytes(), true).map_err(errors::query_error)?;
            if !supplied.is_empty() {
                return Err(errors::error(SqlState::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted"));
            }
        } else {
            session.start(database).map_err(errors::query_error)?;
        }
        if sql.contains(';')
            && session
                .simple_batch(sql)
                .map_err(errors::query_error)?
                .is_some_and(|batch| batch.len() > 1)
        {
            return Err(errors::error(
                SqlState::SYNTAX_ERROR,
                "cannot insert multiple commands into a prepared statement",
            ));
        }
        let Some(metadata) = session
            .prepare_wire(sql.as_bytes(), supplied)
            .map_err(errors::query_error)?
        else {
            return Ok(None);
        };
        if supplied.len() > metadata.parameters.len() {
            return Err(errors::error(
                SqlState::PROTOCOL_VIOLATION,
                "too many parameter types",
            ));
        }
        Ok(Some(Arc::new(PreparedStatement::protocol(
            sql.to_owned(),
            metadata,
        ))))
    }

    pub(super) fn describe(&self, statement: &PreparedStatement) -> PgWireResult<DescribePortalResponse> {
        let session = self.lock();
        let view = session.wire_input();
        let metadata = view.refresh(&statement.metadata).map_err(errors::query_error)?;
        view.validate(statement.sql.as_bytes(), &metadata).map_err(errors::query_error)?;
        let fields = types::fields(&metadata.columns, &Format::UnifiedText).map_err(errors::query_error)?;
        Ok(DescribePortalResponse::new(fields))
    }
}

#[async_trait]
impl QueryParser for ProtocolSession {
    type Statement = Prepared;

    async fn parse_sql<C>(
        &self,
        client: &C,
        sql: &str,
        supplied: &[Option<Type>],
    ) -> PgWireResult<Option<Prepared>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let oids = supplied.iter().map(|ty| ty.as_ref().map_or(0, Type::oid)).collect::<Vec<_>>();
        self.prepare(client, sql, &oids)
    }

    fn get_parameter_types(&self, statement: &Prepared) -> PgWireResult<Vec<Type>> {
        statement
            .metadata
            .parameters
            .iter()
            .map(|ty| types::parameter_type(ty.as_ref()))
            .collect()
    }

    fn get_result_schema(
        &self,
        statement: &Prepared,
        format: Option<&Format>,
    ) -> PgWireResult<Vec<FieldInfo>> {
        types::fields(
            &statement.metadata.columns,
            format.unwrap_or(&Format::UnifiedText),
        )
        .map_err(errors::query_error)
    }
}
