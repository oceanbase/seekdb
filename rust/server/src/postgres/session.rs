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

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use async_trait::async_trait;
use pgwire::api::portal::Format;
use pgwire::api::results::FieldInfo;
use pgwire::api::stmt::QueryParser;
use pgwire::api::{ClientInfo, PidSecretKeyGenerator, RandomPidSecretKeyGenerator, Type};
use pgwire::error::PgWireResult;
use pgwire::messages::startup::SecretKey;
use sql::{PreparedStatement, Session};
use sql_error::SqlState;
use sql_types::Oid;

use super::{errors, types};

pub(super) type Prepared = Arc<PreparedStatement>;

/// Login, Parse, Describe and execution share one SQL session. pgwire can
/// request a parser without retaining COPY state or a cancellation guard.
pub(super) struct ProtocolSession {
    // Fields drop in order: release SQL resources, return the listener slot,
    // then remove the PID and wake callers waiting for termination.
    inner: Mutex<Session>,
    _slot: tokio::sync::OwnedSemaphorePermit,
    registration: OnceLock<sql::BackendRegistration>,
    backend_ids: Arc<RandomPidSecretKeyGenerator>,
    terminate: tokio::sync::watch::Sender<bool>,
}

impl ProtocolSession {
    pub(super) fn new(
        session: Session,
        backend_ids: Arc<RandomPidSecretKeyGenerator>,
        terminate: tokio::sync::watch::Sender<bool>,
        slot: tokio::sync::OwnedSemaphorePermit,
    ) -> Self {
        Self { inner: Mutex::new(session), _slot: slot, registration: OnceLock::new(), backend_ids, terminate }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Session> {
        self.inner.lock().expect("SQL session lock poisoned")
    }
}

impl PidSecretKeyGenerator for ProtocolSession {
    fn generate(&self, client: &dyn ClientInfo) -> (i32, SecretKey) {
        // Both login paths allocate from the listener before BackendKeyData
        // and ReadyForQuery. An idle client may never send a first query.
        let mut session = self.lock();
        loop {
            let (pid, secret) = self.backend_ids.generate(client);
            let terminate = self.terminate.clone();
            if let Some(registration) = session.try_register_backend(pid, move || { terminate.send_replace(true); }) {
                assert!(self.registration.set(registration).is_ok(), "backend already registered");
                return (pid, secret);
            }
        }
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
        let database = client.metadata().get("database").map(String::as_str);
        let mut session = self.lock();
        session.start(database).map_err(errors::query_error)?;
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
        let hints = supplied
            .iter()
            .map(|ty| {
                ty.as_ref()
                    .and_then(|ty| Oid(ty.oid()).as_builtin())
                    .map(Oid::sql_type)
            })
            .collect::<Vec<_>>();
        let Some(metadata) = session
            .describe_prepared(sql.as_bytes(), &hints)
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
