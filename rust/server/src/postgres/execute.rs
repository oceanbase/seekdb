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

use super::*;
use pgwire::api::query::send_execution_response;
use pgwire::api::PgWireConnectionState as State;
use pgwire::messages::data::{NoData, ParameterDescription, RowDescription};
use pgwire::messages::extendedquery::PortalSuspended;
use pgwire::messages::response::EmptyQueryResponse;

fn format(codes: &[i16]) -> Format {
    match codes {
        [] => Format::UnifiedText,
        [code] => Format::from(*code),
        codes => Format::Individual(codes.to_vec()),
    }
}

fn check_description(client: &impl ClientInfo, returns_rows: bool) -> PgWireResult<()> {
    if client.transaction_status() == TransactionStatus::Error && returns_rows {
        return Err(errors::error(
            SqlState::IN_FAILED_SQL_TRANSACTION,
            "current transaction is aborted, commands ignored until end of transaction block",
        ));
    }
    Ok(())
}

impl QueryHandler {
    pub(super) async fn describe<C>(&self, client: &mut C, message: Describe) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + futures_util::Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Prepared>,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        let name = message.name.as_deref().unwrap_or_default();
        let (fields, returns_rows) = match message.target_type {
            TARGET_TYPE_BYTE_STATEMENT => {
                self.publish_named(client.portal_store(), message.name.as_deref());
                let (parameters, fields, returns_rows) = match client.portal_store().get_statement(name) {
                    Some(Entry::Value(stmt)) => {
                        let returns_rows = stmt.statement.metadata.returns_rows;
                        check_description(client, returns_rows)?;
                        let description = self.do_describe_statement(client, &stmt).await?;
                        (description.parameters, description.fields, returns_rows)
                    }
                    Some(Entry::Empty) => (Vec::new(), Vec::new(), false),
                    None => return Err(PgWireError::StatementNotFound(name.into())),
                };
                let oids = parameters.iter().map(|ty| ty.oid()).collect();
                client.feed(PgWireBackendMessage::ParameterDescription(ParameterDescription::new(oids))).await?;
                (fields, returns_rows)
            }
            TARGET_TYPE_BYTE_PORTAL => {
                let portal = self.session.lock().portal_description(name).map_err(errors::query_error)?;
                let returns_rows = portal.returns_rows();
                check_description(client, returns_rows)?;
                let fields =
                    types::fields(portal.columns(), &format(&portal.formats)).map_err(errors::query_error)?;
                (fields, returns_rows)
            }
            _ => return Err(PgWireError::InvalidTargetType(message.target_type)),
        };
        let frame = if returns_rows {
            PgWireBackendMessage::RowDescription(RowDescription::new(fields.iter().map(Into::into).collect()))
        } else {
            PgWireBackendMessage::NoData(NoData::new())
        };
        client.send(frame).await?;
        Ok(())
    }

    pub(super) fn run_portal<C>(&self, client: &mut C, name: &str, limit: usize) -> PgWireResult<Option<Response>>
    where
        C: ClientInfo + ClientPortalStore,
        C::PortalStore: PortalStore<Statement = Prepared>,
    {
        let portal = self.session.lock().portal_description(name).map_err(errors::query_error)?;
        let sql = portal.statement.as_ref().map_or("", |stmt| stmt.sql.as_str());
        self.resume_transaction(client, sql);
        let failed = client.transaction_status() == TransactionStatus::Error;
        let format = format(&portal.formats);
        let response = {
            let mut session = self.session.lock();
            let mut output = output::Rows::new(&self.output, &format, Some(portal.columns()));
            output.set_format(&session);
            let reply = session
                .execute_portal(name, limit, failed, |columns, batch, names| output.write(columns, batch, names));
            match reply.transpose() {
                Some(result) => self.complete(&mut session, output, result, client.portal_store()),
                None => {
                    output.flush().map_err(errors::query_error)?;
                    output.report(&mut session).map_err(errors::query_error)?;
                    for notice in session.drain_notices() {
                        output.notice(notice).map_err(errors::query_error)?;
                    }
                    return Ok(None);
                }
            }
        };
        self.finish_execution(client, sql, response).map(Some)
    }

    pub(super) async fn execute_message<C>(&self, client: &mut C, message: Execute) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + futures_util::Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Prepared>,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        if !matches!(client.state(), State::ReadyForQuery) {
            return Err(PgWireError::NotReadyForQuery);
        }
        client.set_state(State::QueryInProgress);
        client.flush().await?;
        let name = message.name.as_deref().unwrap_or_default();
        let response = self.run_portal(client, name, message.max_rows.max(0) as usize)?;
        match response {
            None => client.send(PgWireBackendMessage::PortalSuspended(PortalSuspended::new())).await?,
            Some(Response::EmptyQuery) => {
                client.feed(PgWireBackendMessage::EmptyQueryResponse(EmptyQueryResponse::new())).await?
            }
            Some(Response::Execution(tag)) => send_execution_response(client, tag).await?,
            Some(Response::TransactionStart(tag)) => {
                send_execution_response(client, tag).await?;
                client.set_transaction_status(TransactionStatus::Transaction);
            }
            Some(Response::TransactionEnd(tag)) => {
                send_execution_response(client, tag).await?;
                client.set_transaction_status(TransactionStatus::Idle);
            }
            Some(Response::CopyIn(copy)) => {
                client.set_state(State::CopyInProgress(true));
                return pgwire::api::copy::send_copy_in_response(client, copy).await;
            }
            Some(_) => return Err(PgWireError::NotReadyForQuery),
        }
        client.set_state(State::ReadyForQuery);
        Ok(())
    }
}
