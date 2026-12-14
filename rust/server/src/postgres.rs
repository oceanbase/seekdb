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
mod errors;
mod numeric;
mod output;
mod types;

use std::io;
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sql::RowStore;
use sql_error::SqlState;
use futures_util::SinkExt;
use pgwire::api::auth::sasl::scram::{gen_salted_password, ScramAuth, SCRAM_ITERATIONS};
use pgwire::api::auth::sasl::SASLAuthStartupHandler;
use pgwire::api::auth::{
    AuthSource, DefaultServerParameterProvider, LoginInfo, Password, StartupHandler,
};
use pgwire::api::portal::{Format, Portal, PortalExecutionState};
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::results::{FieldInfo, Response, Tag};
use pgwire::api::stmt::QueryParser;
use pgwire::api::store::{Entry, PortalStore};
use pgwire::api::{
    ClientInfo, ClientPortalStore, NoopHandler, PgWireServerHandlers, Type, DEFAULT_NAME,
};
use pgwire::error::{PgWireError, PgWireResult};
use pgwire::messages::extendedquery::Execute;
use pgwire::messages::response::TransactionStatus;
use pgwire::messages::simplequery::Query;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage};
use row_data::Value;
use variables::instance::Config;

use sql::{PreparedMetadata, Reply, Session};

pub(crate) enum Authentication {
    Local(RowStore),
    Scram(SASLAuthStartupHandler<DefaultServerParameterProvider>),
}

#[async_trait]
impl StartupHandler for Authentication {
    async fn on_startup<C>(
        &self,
        client: &mut C,
        message: PgWireFrontendMessage,
    ) -> PgWireResult<()>
    where
        C: ClientInfo + futures_util::Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        match self {
            Self::Scram(handler) => handler.on_startup(client, message).await,
            Self::Local(instance) => {
                if let PgWireFrontendMessage::Startup(startup) = &message {
                    let user = startup.parameters.get("user").map(String::as_str);
                    let database = startup.parameters.get("database").map(String::as_str);
                    validate_account(instance, user, database)?;
                }
                NoopHandler.on_startup(client, message).await
            }
        }
    }
}

struct RootPassword {
    instance: RowStore,
    salt: [u8; 16],
    salted_password: Vec<u8>,
}

impl std::fmt::Debug for RootPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootPassword").finish_non_exhaustive()
    }
}

#[async_trait]
impl AuthSource for RootPassword {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<Password> {
        validate_account(&self.instance, login.user(), login.database())?;
        Ok(Password::new(
            Some(self.salt.to_vec()),
            self.salted_password.clone(),
        ))
    }
}

fn validate_account(
    instance: &RowStore,
    user: Option<&str>,
    database: Option<&str>,
) -> PgWireResult<()> {
    if user != Some("root") {
        return Err(PgWireError::InvalidPassword(user.unwrap_or("").to_owned()));
    }
    let database = database.unwrap_or(native_catalog::DEFAULT_DATABASE);
    if !instance.database_exists(database).map_err(errors::query_error)? {
        let mut diagnostic = sql_error::Diagnostic::error(
            SqlState::INVALID_CATALOG_NAME,
            format!("database {database:?} does not exist"),
        );
        diagnostic.severity = sql_error::Severity::Fatal;
        return Err(errors::diagnostic(diagnostic));
    }
    Ok(())
}

pub(crate) fn authentication(
    password: Option<&str>,
    instance: RowStore,
) -> Arc<Authentication> {
    let Some(password) = password else {
        return Arc::new(Authentication::Local(instance));
    };
    let salt = rand::random::<[u8; 16]>();
    let password = RootPassword {
        instance,
        salt,
        salted_password: gen_salted_password(password, &salt, SCRAM_ITERATIONS),
    };
    let mut parameters = DefaultServerParameterProvider::default();
    parameters.server_version = "16.6 (seekdb)".into();
    Arc::new(Authentication::Scram(
        SASLAuthStartupHandler::new(Arc::new(parameters))
            .with_scram(ScramAuth::new(Arc::new(password))),
    ))
}

pub(crate) fn serve(
    stream: &TcpStream,
    instance: RowStore,
    config: Arc<Config>,
    id: u32,
    authentication: Arc<Authentication>,
) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    stream.set_nodelay(true)?;
    let peer = stream.try_clone()?;
    let query = Arc::new(QueryHandler {
        requests: Arc::new(AtomicU64::new(1)),
        session: Arc::new(Mutex::new(Session::new(
            instance,
            config,
            move || crate::shutdown::requested() || closed(&peer),
            id,
        ))),
        output: Arc::new(stream.try_clone()?),
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let stream = tokio::net::TcpStream::from_std(stream.try_clone()?)?;
        pgwire::tokio::process_socket(
            stream,
            None,
            Connection {
                authentication,
                query,
            },
        )
        .await
    })
}

struct Connection {
    authentication: Arc<Authentication>,
    query: Arc<QueryHandler>,
}

impl PgWireServerHandlers for Connection {
    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        Arc::clone(&self.authentication)
    }

    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        Arc::clone(&self.query)
    }

    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        Arc::clone(&self.query)
    }
}

struct QueryHandler {
    requests: Arc<AtomicU64>,
    session: Arc<Mutex<Session>>,
    output: Arc<TcpStream>,
}

#[derive(Clone)]
struct Prepared {
    sql: String,
    metadata: PreparedMetadata,
}

impl QueryHandler {
    fn request<T>(
        &self,
        operation: &'static str,
        database: Option<&str>,
        execute: impl FnOnce(&mut Session) -> error::Result<T>,
    ) -> PgWireResult<T> {
        use tracing::level_filters::LevelFilter;

        let request_id = self.requests.fetch_add(1, Ordering::Relaxed);
        let enter = || tracing::warn_span!("request", request_id, operation).entered();
        // Only debug logging needs a span during successful execution. Otherwise
        // create it on error, before converting the cause to a PG diagnostic.
        let span = (LevelFilter::current() >= LevelFilter::DEBUG).then(enter);
        tracing::debug!("processing SQL request");
        let mut session = self.session.lock().unwrap();
        session.start(database).and_then(|_| execute(&mut session)).map_err(|error| {
            let _request = span.unwrap_or_else(enter);
            errors::query_error(error)
        })
    }

    fn resume_at_savepoint(&self, client: &mut impl ClientInfo, sql: &str) {
        if client.transaction_status() == TransactionStatus::Error
            && self
                .session
                .lock()
                .unwrap()
                .rolls_back_to_savepoint(sql.as_bytes())
        {
            // pgwire preserves the failed state when processing TransactionStart.
            // An invalid savepoint returns an error and moves the client back to it.
            client.set_transaction_status(TransactionStatus::Transaction);
        }
    }

    fn execute(
        &self,
        sql: &str,
        prepared: Option<(&Prepared, &[Value])>,
        database: Option<&str>,
        format: &Format,
        failed: bool,
    ) -> PgWireResult<Response> {
        let operation = if prepared.is_some() { "execute" } else { "query" };
        self.request(operation, database, |session| {
            let expected = prepared.map(|(statement, _)| statement.metadata.columns.as_slice());
            let mut output = output::Rows::new(&self.output, format, expected);
            let parameters = prepared.map(|(statement, values)| (&statement.metadata, values));
            match session.query(sql.as_bytes(), parameters, failed, |columns, batch| {
                output.write(columns, batch)
            })? {
                Reply::Rows => Ok(Response::Execution(
                    Tag::new("SELECT").with_rows(output.count()),
                )),
                reply => Ok(response(reply)),
            }
        })
    }
}

fn response(reply: Reply) -> Response {
    let Reply::Command(command, rows) = reply else {
        unreachable!()
    };
    let tag = Tag::new(command);
    match (command, rows) {
        ("BEGIN" | "ROLLBACK TO", _) => Response::TransactionStart(tag),
        ("COMMIT" | "ROLLBACK", _) => Response::TransactionEnd(tag),
        ("INSERT", Some(rows)) => Response::Execution(tag.with_oid(0).with_rows(rows as usize)),
        (_, Some(rows)) => Response::Execution(tag.with_rows(rows as usize)),
        (_, None) => Response::Execution(tag),
    }
}

#[async_trait]
impl SimpleQueryHandler for QueryHandler {
    async fn on_query<C>(&self, client: &mut C, query: Query) -> PgWireResult<()>
    where
        C: ClientInfo
            + ClientPortalStore
            + futures_util::Sink<PgWireBackendMessage>
            + Unpin
            + Send
            + Sync,
        C::PortalStore: PortalStore,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        self.resume_at_savepoint(client, &query.query);
        self._on_query(client, query).await
    }

    async fn do_query<C>(&self, client: &mut C, query: &str) -> PgWireResult<Vec<Response>>
    where
        C: ClientInfo
            + ClientPortalStore
            + futures_util::Sink<pgwire::messages::PgWireBackendMessage>
            + Unpin
            + Send
            + Sync,
        C::PortalStore: PortalStore,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        client.flush().await?;
        let failed = client.transaction_status() == TransactionStatus::Error;
        let response = self.execute(
            query,
            None,
            client.metadata().get("database").map(String::as_str),
            &Format::UnifiedText,
            failed,
        )?;
        Ok(vec![response])
    }
}

#[async_trait]
impl QueryParser for QueryHandler {
    type Statement = Prepared;

    async fn parse_sql<C>(
        &self,
        client: &C,
        sql: &str,
        _: &[Option<Type>],
    ) -> PgWireResult<Option<Prepared>>
    where
        C: ClientInfo + Unpin + Send + Sync,
    {
        let database = client.metadata().get("database").map(String::as_str);
        self.request("parse", database, |session| {
            let metadata = session.describe_prepared(sql.as_bytes())?;
            Ok(Some(Prepared { sql: sql.to_owned(), metadata }))
        })
    }

    fn get_parameter_types(&self, statement: &Prepared) -> PgWireResult<Vec<Type>> {
        Ok(statement
            .metadata
            .parameters
            .iter()
            .map(|ty| types::parameter_type(*ty))
            .collect())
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

#[async_trait]
impl ExtendedQueryHandler for QueryHandler {
    type Statement = Prepared;
    type QueryParser = Self;

    fn query_parser(&self) -> Arc<Self::QueryParser> {
        Arc::new(Self {
            requests: Arc::clone(&self.requests),
            session: Arc::clone(&self.session),
            output: Arc::clone(&self.output),
        })
    }

    async fn on_execute<C>(&self, client: &mut C, message: Execute) -> PgWireResult<()>
    where
        C: ClientInfo
            + ClientPortalStore
            + futures_util::Sink<PgWireBackendMessage>
            + Unpin
            + Send
            + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        if let Some(Entry::Value(portal)) = client
            .portal_store()
            .get_portal(message.name.as_deref().unwrap_or(DEFAULT_NAME))
        {
            self.resume_at_savepoint(client, &portal.statement.statement.sql);
        }
        self._on_execute(client, message).await
    }

    async fn do_query<C>(
        &self,
        client: &mut C,
        portal: &Portal<Prepared>,
        max_rows: usize,
    ) -> PgWireResult<Response>
    where
        C: ClientInfo
            + ClientPortalStore
            + futures_util::Sink<pgwire::messages::PgWireBackendMessage>
            + Unpin
            + Send
            + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        if max_rows != 0 {
            return Err(errors::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                "suspended PostgreSQL portals are not supported",
            ));
        }
        let statement = &portal.statement.statement;
        let parameters = types::parameters(portal)?;
        client.flush().await?;
        let response = self.execute(
            &statement.sql,
            Some((statement, &parameters)),
            client.metadata().get("database").map(String::as_str),
            &portal.result_column_format,
            client.transaction_status() == TransactionStatus::Error,
        )?;
        *portal.state().lock().await = PortalExecutionState::Finished;
        Ok(response)
    }
}

/// Peek without consuming the next command or changing socket configuration.
fn closed(stream: &TcpStream) -> bool {
    // Observe a FIN even if the receive queue still holds another command.
    #[cfg(target_os = "linux")]
    let event = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let event = 0;
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: event,
        revents: 0,
    };
    // SAFETY: the socket and fd live through the nonblocking poll.
    if unsafe { libc::poll(&mut fd, 1, 0) } > 0
        && fd.revents & (event | libc::POLLHUP | libc::POLLERR) != 0
    {
        return true;
    }
    let mut byte = 0u8;
    // SAFETY: the socket and the one-byte destination live through the call.
    let read = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        )
    };
    if read >= 0 {
        read == 0
    } else {
        !matches!(
            io::Error::last_os_error().kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        )
    }
}
