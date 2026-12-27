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
mod array;
mod catalog_value;
mod copy;
mod errors;
mod numeric;
#[cfg(unix)]
mod native_trigger;
mod output;
mod parameters;
mod types;

use futures_channel::oneshot;
use pgwire::api::cancel::{CancelHandler, DefaultCancelHandler};
use pgwire::api::{ConnectionGuard, ConnectionHandle, ConnectionManager};
use std::io;
use std::net::{IpAddr, TcpStream};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

static CANCELLATIONS: LazyLock<Arc<ConnectionManager>> = LazyLock::new(Arc::default);
type CancelSignal = Arc<Mutex<Option<oneshot::Receiver<()>>>>;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use pgwire::api::auth::sasl::scram::{ScramAuth, ScramSecret};
use pgwire::api::auth::sasl::SASLAuthStartupHandler;
use pgwire::api::auth::{
    self, AuthSource, LoginInfo, Password, StartupHandler,
};
use pgwire::api::portal::{Format, Portal, PortalExecutionState};
use pgwire::api::query::{ExtendedQueryHandler, SimpleQueryHandler};
use pgwire::api::results::{FieldInfo, Response, Tag};
use pgwire::api::stmt::{QueryParser, StoredStatement};
use pgwire::api::store::{Entry, PortalStore};
use pgwire::api::{
    ClientInfo, ClientPortalStore, ErrorHandler, PidSecretKeyGenerator, RandomPidSecretKeyGenerator, PgWireServerHandlers, Type, DEFAULT_NAME,
};
use pgwire::error::{PgWireError, PgWireResult};
use pgwire::messages::extendedquery::{
    Bind, BindComplete, Close, CloseComplete, Describe, Execute, Parse, ParseComplete, Sync as PgSync, TARGET_TYPE_BYTE_PORTAL,
    TARGET_TYPE_BYTE_STATEMENT,
};
use pgwire::messages::response::{GssEncResponse, SslResponse, TransactionStatus};
use pgwire::messages::simplequery::Query;
use pgwire::messages::{PgWireBackendMessage, PgWireFrontendMessage, SslNegotiationMetaMessage};
use pgwire::tokio::server::PgWireMessageServerCodec;
use tokio_util::codec::Framed;
use values::ScalarValue;
use sql::RowStore;
use sql_error::SqlState;
use variables::instance::Config;

use sql::{PreparedStatement, Reply, Session};
use ::sql_types::Oid;

pub(crate) struct Authentication {
    instance: RowStore,
    local_only: bool,
}

impl Authentication {
    pub(crate) fn allows_peer(&self, peer: IpAddr) -> bool {
        !self.local_only || peer.is_loopback()
    }
}

pub(crate) fn authentication(instance: RowStore) -> io::Result<Arc<Authentication>> {
    let root = instance.login_role("root")
        .map_err(|_| io::Error::other("cannot read bootstrap role"))?
        .ok_or_else(|| io::Error::other("missing bootstrap login"))?;
    Ok(Arc::new(Authentication { instance, local_only: !root.has_password() }))
}

// Each startup handler owns its challenge. Never share a pending login across sockets.
struct Account {
    instance: RowStore,
    role: OnceLock<sql::LoginRole>,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account").finish_non_exhaustive()
    }
}

impl Account {
    fn lookup(&self, user: &str) -> PgWireResult<sql::LoginRole> {
        self.instance.login_role(user).map_err(errors::query_error)?
            .ok_or_else(|| PgWireError::InvalidPassword(user.to_owned()))
    }
}

#[async_trait]
impl AuthSource for Account {
    async fn get_password(&self, login: &LoginInfo) -> PgWireResult<Password> {
        Err(PgWireError::InvalidPassword(login.user().unwrap_or_default().to_owned()))
    }

    async fn get_scram_secret(&self, login: &LoginInfo) -> PgWireResult<(ScramSecret, Option<()>)> {
        let name = login.user().unwrap_or_default();
        let invalid = || PgWireError::InvalidPassword(name.to_owned());
        let role = self.lookup(name)?;
        let verifier = role.scram().ok_or_else(invalid)?;
        self.role.set(role).map_err(|_| invalid())?;
        Ok((ScramSecret::Verifier {
            salt: verifier.salt,
            iterations: verifier.iterations.get() as usize,
            stored_key: verifier.stored.to_vec(),
            server_key: verifier.server.to_vec(),
        }, None))
    }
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
    let signal: CancelSignal = Arc::default();
    // The optional native C host uses a Unix socket pair for cancellable IPC.
    #[cfg(unix)]
    let trigger_host = native_trigger::configured();
    #[cfg(windows)]
    let trigger_host = None;
    let query = Arc::new(QueryHandler {
        input: Arc::default(),
        signal: signal.clone(),
        registration: Arc::default(),
        session: Arc::new(Mutex::new(Session::new(
            instance,
            config,
            move || {
                crate::shutdown::requested()
                    || closed(&peer)
                    || signal
                        .lock()
                        .unwrap()
                        .as_mut()
                        .is_some_and(|rx| !matches!(rx.try_recv(), Ok(None)))
            },
            id,
        ).with_trigger_host(trigger_host))),
        output: Arc::new(stream.try_clone()?),

    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let stream = tokio::net::TcpStream::from_std(stream.try_clone()?)?;
        Connection { authentication, query }.serve(stream).await
    })
}

enum Batch {
    Complete(Tag),
    Input(pgwire::api::results::CopyResponse),
}

struct Connection {
    authentication: Arc<Authentication>,
    query: Arc<QueryHandler>,
}

struct Login {
    account: Arc<Account>,
    local_only: bool,
    handler: SASLAuthStartupHandler<parameters::Provider>,
    session: Arc<Mutex<Session>>,
    scram_challenge: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl StartupHandler for Login {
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
        // Acquire the database guard before pgwire can send ReadyForQuery.
        // A failed handshake drops the session along with the connection.
        if let PgWireFrontendMessage::Startup(startup) = &message {
            // A new passwordless instance accepts only local bootstrap access.
            // Once root has a verifier, even loopback clients must prove it.
            if self.local_only {
                let user = startup.parameters.get("user").map_or("", String::as_str);
                let role = self.account.lookup(user)?;
                if user == "root" && !role.has_password() {
                    auth::protocol_negotiation(client, startup).await?;
                    auth::save_startup_parameters_to_metadata(client, startup);
                    self.admit(client, &role)?;
                    static GENERATOR: LazyLock<RandomPidSecretKeyGenerator> = LazyLock::new(Default::default);
                    let (pid, secret) = GENERATOR.generate(client);
                    client.set_pid_and_secret_key(pid, secret);
                    return auth::finish_authentication(client, &parameters::Provider).await;
                }
            }
        }
        if matches!(message, PgWireFrontendMessage::PasswordMessageFamily(_))
            && self.scram_challenge.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            let role = self.account.role.get().ok_or_else(|| PgWireError::InvalidPassword(String::new()))?;
            self.admit(client, role)?;
        }
        self.handler.on_startup(client, message).await
    }
}

type PlainSocket = Framed<tokio::net::TcpStream, PgWireMessageServerCodec<Prepared>>;

// This listener has no TLS acceptor. Use pgwire's codec on plain TCP so
// every read and write in the session can use the concrete stream type.
async fn plain_socket(stream: tokio::net::TcpStream) -> io::Result<Option<PlainSocket>> {
    use pgwire::api::{DefaultClient, PgWireConnectionState};

    let client = DefaultClient::new(stream.peer_addr()?, false);
    stream.set_nodelay(true)?;
    // A direct TLS handshake starts with the TLS handshake record type.
    let mut first = [0];
    if stream.peek(&mut first).await? == 1 && first[0] == 0x16 {
        return Ok(None);
    }

    let mut socket = Framed::new(stream, PgWireMessageServerCodec::new(client));
    let (mut ssl, mut gss) = (false, false);
    while !ssl || !gss {
        let Some(Ok(PgWireFrontendMessage::SslNegotiation(request))) = socket.next().await else {
            return Ok(None);
        };
        let reply = match request {
            SslNegotiationMetaMessage::PostgresSsl(_) => {
                ssl = true;
                PgWireBackendMessage::SslResponse(SslResponse::Refuse)
            }
            SslNegotiationMetaMessage::PostgresGss(_) => {
                gss = true;
                PgWireBackendMessage::GssEncResponse(GssEncResponse::Refuse)
            }
            // The codec leaves Startup and CancelRequest in the input buffer.
            SslNegotiationMetaMessage::None => break,
        };
        socket.send(reply).await?;
    }
    socket.set_state(PgWireConnectionState::AwaitingStartup);
    Ok(Some(socket))
}

impl Connection {
    // pgwire normally ends a simple query on CopyDone. A COPY in a batch
    // must resume its remaining statements before sending ReadyForQuery.
    async fn serve(self, stream: tokio::net::TcpStream) -> io::Result<()> {
        use pgwire::api::PgWireConnectionState as State;
        use pgwire::tokio::server::{process_error, process_message};
        use tokio::time::{Duration, Instant, timeout_at};

        let deadline = Instant::now() + Duration::from_secs(60);
        let Ok(socket) = timeout_at(deadline, plain_socket(stream)).await else {
            return Ok(());
        };
        let Some(mut socket) = socket? else { return Ok(()) };
        let startup = self.startup_handler();
        let cancel = self.cancel_handler();
        loop {
            let next = match socket.state() {
                State::AwaitingStartup | State::AuthenticationInProgress => {
                    timeout_at(deadline, socket.next()).await.unwrap_or(None)
                }
                _ => {
                    let end = self.query.session.lock().unwrap().transaction_deadline();
                    if let Some(end) = end {
                        let next = timeout_at(Instant::from_std(end), socket.next()).await;
                        // A buffered command can win the poll even after expiry.
                        match next {
                            Ok(message) if std::time::Instant::now() < end => message,
                            _ => {
                                let mut error = errors::diagnostic(sql_error::Diagnostic::transaction_timeout());
                                errors::ProtocolErrors.on_error(&socket, &mut error);
                                process_error(&mut socket, error, true).await?;
                                break;
                            }
                        }
                    } else {
                        socket.next().await
                    }
                }
            };
            let Some(Ok(message)) = next else { break };
            if matches!(message, PgWireFrontendMessage::Terminate(_)) { break; }
            let cancelling = matches!(message, PgWireFrontendMessage::CancelRequest(_));
            let start = if socket.transaction_status() == TransactionStatus::Idle
                && matches!(socket.state(), State::ReadyForQuery)
                && matches!(message, PgWireFrontendMessage::Parse(_) | PgWireFrontendMessage::Bind(_)
                    | PgWireFrontendMessage::Describe(_) | PgWireFrontendMessage::Execute(_))
            {
                let database = socket.metadata().get("database").map(String::as_str);
                self.query.session.lock().unwrap().start_extended_command(database).map_err(errors::query_error)
            } else {
                Ok(())
            };
            let extended = match socket.state() {
                State::CopyInProgress(extended) => extended,
                _ => message.is_extended_query() && !matches!(message, PgWireFrontendMessage::Sync(_)),
            };
            let resume = if matches!(socket.state(), State::CopyInProgress(false))
                && matches!(message, PgWireFrontendMessage::CopyDone(_))
            {
                self.query.take_remainder()
            } else {
                None
            };
            let result = if let Err(error) = start {
                Err(error)
            } else if let Some(rest) = resume {
                socket.set_state(State::QueryInProgress);
                let pending = self.query.complete_input().map(Some);
                let statements: Vec<_> = rest.iter().map(String::as_str).collect();
                self.query.run_batch(&mut socket, &statements, pending).await
            } else {
                process_message(message, &mut socket, startup.clone(), self.query.clone(),
                    self.query.clone(), self.query.clone(), cancel.clone()).await
            };
            if let Err(mut error) = result {
                self.query.on_error(&socket, &mut error);
                let fatal = error.is_fatal();
                // A fatal error closes the socket without ReadyForQuery.
                process_error(&mut socket, error, extended || fatal).await?;
                if fatal { break; }
            }
            if cancelling { break; }
        }
        Ok(())
    }
}

impl PgWireServerHandlers for Connection {
    fn error_handler(&self) -> Arc<impl ErrorHandler> {
        Arc::clone(&self.query)
    }

    fn cancel_handler(&self) -> Arc<impl CancelHandler> {
        Arc::new(DefaultCancelHandler::new(CANCELLATIONS.clone()))
    }

    fn startup_handler(&self) -> Arc<impl StartupHandler> {
        let account = Arc::new(Account {
            instance: self.authentication.instance.clone(),
            role: OnceLock::new(),
        });
        Arc::new(Login {
            local_only: self.authentication.local_only,
            handler: SASLAuthStartupHandler::new(Arc::new(parameters::Provider))
                .with_scram(ScramAuth::new(account.clone())),
            account,
            session: self.query.session.clone(),
            scram_challenge: Default::default(),
        })
    }

    fn copy_handler(&self) -> Arc<impl pgwire::api::copy::CopyHandler> {
        Arc::clone(&self.query)
    }

    fn simple_query_handler(&self) -> Arc<impl SimpleQueryHandler> {
        Arc::clone(&self.query)
    }

    fn extended_query_handler(&self) -> Arc<impl ExtendedQueryHandler> {
        Arc::clone(&self.query)
    }
}

struct QueryHandler {
    input: Arc<Mutex<Option<copy::Input>>>,
    registration: Arc<OnceLock<(Arc<ConnectionHandle>, ConnectionGuard)>>,
    signal: CancelSignal,
    session: Arc<Mutex<Session>>,
    output: Arc<TcpStream>,
}

type Prepared = Arc<PreparedStatement>;

fn portal_name(name: &str) -> &str {
    if name == DEFAULT_NAME { "" } else { name }
}

impl ErrorHandler for QueryHandler {
    fn on_error<C: ClientInfo>(&self, client: &C, error: &mut PgWireError) {
        if client.transaction_status() == TransactionStatus::Idle {
            if let Err(failure) = self.session.lock().unwrap().finish_extended_block(false) {
                *error = errors::query_error(failure);
            }
        } else if client.transaction_status() == TransactionStatus::Transaction {
            let mut session = self.session.lock().unwrap();
            if let Err(failure) = session.abort_failed_scope() {
                *error = errors::query_error(failure);
            }
            let mut output = output::Rows::new(&self.output, &Format::UnifiedText, None);
            if let Err(failure) = output.report(&mut session) {
                *error = errors::query_error(failure);
            }
        }
        errors::ProtocolErrors.on_error(client, error);
    }
}

impl QueryHandler {
    // A dedicated connection delivers the cancel while the session worker
    // waits synchronously. Replace the signal before each frontend operation.
    async fn start_query(&self, client: &impl ClientInfo) {
        let (handle, _) = self.registration.get_or_init(|| {
            let (pid, secret) = client.pid_and_secret_key();
            self.session.lock().unwrap().register_backend(pid);
            CANCELLATIONS.register(pid, secret)
        });
        let signal = handle.start_query().await;
        *self.signal.lock().unwrap() = Some(signal);
    }

    // A failed COMMIT (e.g. a deferred constraint violation) has already
    // rolled back the transaction. Ordinary statement errors still enter E.
    fn finish_execution<C>(
        &self,
        client: &mut C,
        sql: &str,
        result: PgWireResult<Response>,
    ) -> PgWireResult<Response>
    where
        C: ClientInfo + ClientPortalStore,
        C::PortalStore: PortalStore,
    {
        if result.is_err() && client.transaction_status() == TransactionStatus::Transaction
            && self.session.lock().unwrap().ended_transaction(sql.as_bytes())
        {
            client.set_transaction_status(TransactionStatus::Idle);
            client.portal_store().clear_portals();
        } else if matches!(result, Ok(Response::TransactionEnd(_))) {
            client.portal_store().clear_portals();
        }
        result
    }

    fn resume_transaction(&self, client: &mut impl ClientInfo, sql: &str) {
        if client.transaction_status() == TransactionStatus::Error
            && self
                .session
                .lock()
                .unwrap()
                .resumes_transaction(sql.as_bytes())
        {
            // pgwire preserves the failed state when processing TransactionStart.
            // An invalid savepoint returns an error and moves the client back to it.
            client.set_transaction_status(TransactionStatus::Transaction);
        }
    }

    // SQL PREPARE shares the session namespace with Parse. Materialize its
    // protocol wrapper only when the first Describe or Bind needs it.
    fn publish_named(&self, store: &impl PortalStore<Statement = Prepared>, name: Option<&str>) {
        let Some(name) = name else { return };
        if store.get_statement(name).is_none() {
            if let Some(statement) = self.session.lock().unwrap().named_statement(name) {
                store.put_statement(Arc::new(StoredStatement::new(
                    name.to_owned(), statement, Vec::new(),
                )));
            }
        }
    }

    // Rows are streamed directly to the socket. Complete each intermediate
    // command before emitting the next row description, and delay the final
    // completion until deferred constraints and the implicit commit succeed.
    fn execute_batch<C>(&self, client: &mut C, statements: &[&str], mut pending: Option<Tag>) -> PgWireResult<Batch>
    where
        C: ClientInfo + ClientPortalStore,
        C::PortalStore: PortalStore,
    {
        for (index, &sql) in statements.iter().enumerate() {
            if let Some(tag) = pending.take() {
                let message = pgwire::messages::response::CommandComplete::from(tag);
                output::Rows::new(&self.output, &Format::UnifiedText, None)
                    .send(&message).map_err(errors::query_error)?;
            }
            self.resume_transaction(client, sql);
            let status = client.transaction_status();
            if status != TransactionStatus::Error {
                self.session.lock().unwrap()
                    .start_simple_statement(sql, status == TransactionStatus::Idle)
                    .map_err(errors::query_error)?;
            }
            let response = self.execute(
                sql, None, client.metadata().get("database").map(String::as_str),
                &Format::UnifiedText, status == TransactionStatus::Error, client.portal_store(),
            );
            pending = Some(match self.finish_execution(client, sql, response)? {
                Response::Execution(tag) => tag,
                Response::CopyIn(response) => {
                    self.suspend_batch(&statements[index + 1..])?;
                    return Ok(Batch::Input(response));
                }
                Response::TransactionStart(tag) => {
                    client.set_transaction_status(TransactionStatus::Transaction);
                    tag
                }
                Response::TransactionEnd(tag) => {
                    client.set_transaction_status(TransactionStatus::Idle);
                    tag
                }
                _ => return Err(errors::query_error(sql_error::unsupported())),
            });
        }
        pending.map(Batch::Complete).ok_or_else(|| errors::query_error(sql_error::invalid_row()))
    }

    async fn run_batch<C>(
        &self, client: &mut C, statements: &[&str], pending: PgWireResult<Option<Tag>>,
    ) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + futures_util::Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        let result = pending.and_then(|tag| self.execute_batch(client, statements, tag));
        if let Ok(Batch::Input(response)) = result {
            client.set_state(pgwire::api::PgWireConnectionState::CopyInProgress(false));
            return pgwire::api::copy::send_copy_in_response(client, response).await;
        }
        if client.transaction_status() == TransactionStatus::Idle {
            let mut session = self.session.lock().unwrap();
            session.finish_simple_block(result.is_ok()).map_err(errors::query_error)?;
            output::Rows::new(&self.output, &Format::UnifiedText, None)
                .report(&mut session).map_err(errors::query_error)?;
        }
        let Batch::Complete(tag) = result? else { unreachable!() };
        pgwire::api::query::send_execution_response(client, tag).await?;
        client.set_state(pgwire::api::PgWireConnectionState::ReadyForQuery);
        let status = client.transaction_status();
        pgwire::api::query::send_ready_for_query(client, status).await
    }

    fn execute(
        &self,
        sql: &str,
        prepared: Option<(&Portal<Prepared>, &[ScalarValue])>,
        database: Option<&str>,
        format: &Format,
        failed: bool,
        store: &impl PortalStore,
    ) -> PgWireResult<Response> {
        let expected = prepared.map(|(portal, _)| portal.statement.statement.metadata.columns.as_slice());
        let mut output = output::Rows::new(&self.output, format, expected);
        let mut session = self.session.lock().unwrap();
        session.start(database).map_err(errors::query_error)?;
        output.set_format(&session);
        let parameters = prepared.map(|(portal, values)| (&portal.statement.statement.metadata, values));
        let mut execute = |session: &mut Session| {
            session.query(sql.as_bytes(), parameters, failed, |columns, batch, names| {
                output.write(columns, batch, names)
            })
        };
        let reply = match prepared {
            Some((portal, _)) => session.with_portal(portal_name(&portal.name), execute),
            None => execute(&mut session),
        };
        for name in session.take_closed_portals() {
            store.rm_portal(if name.is_empty() { DEFAULT_NAME } else { &name });
        }
        // Complete rows precede both CommandComplete and ErrorResponse.
        output.flush().map_err(errors::query_error)?;
        if reply.is_ok() {
            output.report(&mut session).map_err(errors::query_error)?;
        }
        let result = match reply {
            Ok(Reply::Empty) => Ok(Response::EmptyQuery),
            Ok(Reply::Copy(copy)) => self.start_copy(&mut session, *copy),
            Ok(Reply::Rows) => Ok(Response::Execution(
                Tag::new("SELECT").with_rows(output.count()),
            )),
            Ok(Reply::Deallocate(name)) => {
                store.rm_statement(&name);
                Ok(Response::Execution(Tag::new("DEALLOCATE")))
            }
            Ok(Reply::DiscardAll(names)) => {
                store.clear_portals();
                store.rm_statement(DEFAULT_NAME);
                for name in names {
                    store.rm_statement(&name);
                }
                Ok(Response::Execution(Tag::new("DISCARD ALL")))
            }
            Ok(Reply::DeallocateAll(names)) => {
                for name in names {
                    store.rm_statement(&name);
                }
                Ok(Response::Execution(Tag::new("DEALLOCATE ALL")))
            }
            Ok(Reply::Command(command @ ("COMMIT AND CHAIN" | "ROLLBACK AND CHAIN"), _)) => {
                store.clear_portals();
                let tag = if command == "COMMIT AND CHAIN" { "COMMIT" } else { "ROLLBACK" };
                Ok(Response::TransactionStart(Tag::new(tag)))
            }
            Ok(reply) => Ok(response(reply)),
            Err(error) => Err(errors::query_error(error)),
        };
        // File COPY executes during start_copy and can itself raise notices.
        for notice in session.drain_notices() {
            output.notice(notice).map_err(errors::query_error)?;
        }
        result
    }
}

fn response(reply: Reply) -> Response {
    let Reply::Command(command, rows) = reply else {
        unreachable!()
    };
    let tag = Tag::new(command);
    match (command, rows) {
        ("BEGIN" | "START TRANSACTION", _) => Response::TransactionStart(tag),
        // PostgreSQL reports ROLLBACK for both forms. A savepoint rollback
        // keeps the transaction open for the next ReadyForQuery message.
        ("ROLLBACK TO", _) => Response::TransactionStart(Tag::new("ROLLBACK")),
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
        self.start_query(client).await;
        if !matches!(client.state(), pgwire::api::PgWireConnectionState::ReadyForQuery) {
            return Err(PgWireError::NotReadyForQuery);
        }
        client.portal_store().rm_portal(DEFAULT_NAME);
        self.session.lock().unwrap().forget_portal("");
        let batch = if query.query.contains(';') {
            let mut session = self.session.lock().unwrap();
            session.start(client.metadata().get("database").map(String::as_str))
                .map_err(errors::query_error)?;
            session.simple_batch(&query.query).map_err(errors::query_error)?
        } else {
            None
        };
        let Some(statements) = batch else {
            self.resume_transaction(client, &query.query);
            return self._on_query(client, query).await;
        };
        if statements.len() <= 1 {
            let single = statements.first().copied().unwrap_or_default();
            self.resume_transaction(client, single);
            return self._on_query(client, Query::new(single.to_owned())).await;
        }
        client.set_state(pgwire::api::PgWireConnectionState::QueryInProgress);
        client.flush().await?;
        self.run_batch(client, &statements, Ok(None)).await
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
            client.portal_store(),
        );
        Ok(vec![self.finish_execution(client, query, response)?])
    }
}

#[async_trait]
impl QueryParser for QueryHandler {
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
        let mut session = self.session.lock().unwrap();
        session.start(database).map_err(errors::query_error)?;
        if sql.contains(';') && session.simple_batch(sql).map_err(errors::query_error)?
            .is_some_and(|batch| batch.len() > 1)
        {
            return Err(errors::error(SqlState::SYNTAX_ERROR,
                "cannot insert multiple commands into a prepared statement"));
        }
        let hints = supplied
            .iter()
            .map(|ty| {
                ty.as_ref()
                    .and_then(|ty| Oid(ty.oid()).as_builtin())
                    .map(Oid::sql_type)
            })
            .collect::<Vec<_>>();
        let Some(metadata) = session.describe_prepared(sql.as_bytes(), &hints).map_err(errors::query_error)? else {
            return Ok(None);
        };
        if supplied.len() > metadata.parameters.len() {
            return Err(errors::error(SqlState::PROTOCOL_VIOLATION, "too many parameter types"));
        }
        Ok(Some(Arc::new(PreparedStatement::protocol(sql.to_owned(), metadata))))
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

#[async_trait]
impl ExtendedQueryHandler for QueryHandler {
    type Statement = Prepared;
    type QueryParser = Self;

    fn query_parser(&self) -> Arc<Self::QueryParser> {
        Arc::new(Self {
input: self.input.clone(),
            session: Arc::clone(&self.session),
            signal: self.signal.clone(),
            registration: self.registration.clone(),
            output: Arc::clone(&self.output),

        })
    }

    async fn on_parse<C>(&self, client: &mut C, message: Parse) -> PgWireResult<()>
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
        self.start_query(client).await;
        let supplied = types::check_parameter_oids(&message.type_oids)?;
        if client.transaction_status() == TransactionStatus::Error {
            self.session.lock().unwrap().check_transaction_exit(message.query.as_bytes(), true)
                .map_err(errors::query_error)?;
        }
        let parsed = self.parse_sql(client, &message.query, &supplied).await?
            .map(|statement| StoredStatement::new(
                message.name.clone().unwrap_or_else(|| DEFAULT_NAME.to_owned()),
                statement,
                supplied,
            ));
        if let Some(name) = &message.name {
            self.session.lock().unwrap().register_statement(name,
                parsed.as_ref().map(|stmt| Arc::clone(&stmt.statement))).map_err(errors::query_error)?;
        }
        let name = message.name.unwrap_or_else(|| DEFAULT_NAME.to_owned());
        match parsed {
            Some(stmt) => client.portal_store().put_statement(Arc::new(stmt)),
            None => client.portal_store().put_empty_statement(&name),
        }

        client
            .send(PgWireBackendMessage::ParseComplete(ParseComplete::new()))
            .await?;
        Ok(())
    }

    async fn on_describe<C>(&self, client: &mut C, message: Describe) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + futures_util::Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        if message.target_type == TARGET_TYPE_BYTE_STATEMENT {
            self.publish_named(client.portal_store(), message.name.as_deref());
        }
        self._on_describe(client, message).await
    }

    async fn on_bind<C>(&self, client: &mut C, message: Bind) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + futures_util::Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        let store = client.portal_store();
        self.publish_named(store, message.statement_name.as_deref());
        let name = message.statement_name.as_deref().unwrap_or(DEFAULT_NAME);
        let statement = store.get_statement(name)
            .ok_or_else(|| errors::error(SqlState::INVALID_SQL_STATEMENT_NAME,
                format!(r#"prepared statement "{}" does not exist"#, portal_name(name))))?;
        // Bind errors must be sent before BindComplete, even without an Execute.
        let expected = match &statement {
            Entry::Value(stmt) => stmt.statement.metadata.parameters.len(),
            Entry::Empty => 0,
        };
        let supplied = message.parameters.len();
        let formats = message.parameter_format_codes.len();
        if formats > 1 && formats != supplied {
            return Err(errors::error(SqlState::PROTOCOL_VIOLATION,
                format!("bind message has {formats} parameter formats but {supplied} parameters")));
        }
        if supplied != expected {
            return Err(errors::error(SqlState::PROTOCOL_VIOLATION, format!(
                r#"bind message supplies {supplied} parameters, but prepared statement "{}" requires {expected}"#,
                portal_name(name))));
        }
        if client.transaction_status() == TransactionStatus::Error {
            let sql = match &statement {
                Entry::Value(stmt) => stmt.statement.sql.as_bytes(),
                Entry::Empty => &[],
            };
            self.session.lock().unwrap().check_transaction_exit(sql, false).map_err(errors::query_error)?;
        }
        if let Some(portal) = &message.portal_name {
            if store.get_portal(portal).is_some() {
                return Err(errors::error(SqlState::DUPLICATE_CURSOR, format!("cursor \"{portal}\" already exists")));
            }
        }
        match statement {
            Entry::Value(statement) => {
                let portal = Portal::try_new(&message, statement)?;
                self.session.lock().unwrap().bind_portal(
                    portal_name(&portal.name), portal.statement.statement.sql.as_bytes(),
                ).map_err(errors::query_error)?;
                store.put_portal(Arc::new(portal));
            }
            Entry::Empty => {
                self.session.lock().unwrap().bind_portal(message.portal_name.as_deref().unwrap_or(""), &[])
                    .map_err(errors::query_error)?;
                store.put_empty_portal(message.portal_name.as_deref().unwrap_or(DEFAULT_NAME));
            }
        }
        client.send(PgWireBackendMessage::BindComplete(BindComplete::new())).await?;
        Ok(())
    }

    async fn on_sync<C>(&self, client: &mut C, _message: PgSync) -> PgWireResult<()>
    where
        C: ClientInfo + ClientPortalStore + futures_util::Sink<PgWireBackendMessage> + Unpin + Send + Sync,
        C::PortalStore: PortalStore<Statement = Self::Statement>,
        C::Error: std::fmt::Debug,
        PgWireError: From<C::Error>,
    {
        // Sync ends an implicit transaction. Within BEGIN even an unnamed
        // portal may be bound before Sync and executed afterwards.
        let status = client.transaction_status();
        if status == TransactionStatus::Idle {
            let mut session = self.session.lock().unwrap();
            session.clear_bound_portals();
            client.portal_store().clear_portals();
            session.finish_extended_block(true).map_err(errors::query_error)?;
        }
        pgwire::api::query::send_ready_for_query(client, status).await
    }

    async fn on_close<C>(&self, client: &mut C, message: Close) -> PgWireResult<()>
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
        let name = message.name.as_deref().unwrap_or(DEFAULT_NAME);
        match message.target_type {
            TARGET_TYPE_BYTE_STATEMENT => {
                client.portal_store().rm_statement(name);
                self.session.lock().unwrap().close_statement(name);
            }
            TARGET_TYPE_BYTE_PORTAL => {
                self.session.lock().unwrap().forget_portal(portal_name(name));
                client.portal_store().rm_portal(name);
            }
            _ => return Err(errors::error(SqlState::PROTOCOL_VIOLATION, "invalid Close target")),
        }
        client
            .send(PgWireBackendMessage::CloseComplete(CloseComplete::new()))
            .await?;
        Ok(())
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
        self.start_query(client).await;
        if let Some(Entry::Value(portal)) = client
            .portal_store()
            .get_portal(message.name.as_deref().unwrap_or(DEFAULT_NAME))
        {
            self.resume_transaction(client, &portal.statement.statement.sql);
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
        let clock = self.session.lock().unwrap().statement_clock();
        let parameters = types::parameters(portal, Some(&clock))?;
        client.flush().await?;
        let response = self.execute(
            &statement.sql,
            Some((portal, &parameters)),
            client.metadata().get("database").map(String::as_str),
            &portal.result_column_format,
            client.transaction_status() == TransactionStatus::Error,
            client.portal_store(),
        );
        let response = self.finish_execution(client, &statement.sql, response)?;
        *portal.state().lock().await = PortalExecutionState::Finished;
        Ok(response)
    }
}

/// Peek without consuming the next command or changing socket configuration.
fn closed(stream: &TcpStream) -> bool {
    // On Linux observe a FIN even with another command in the receive queue.
    #[cfg(target_os = "linux")]
    if crate::socket_wait::peer_hung_up(stream) {
        return true;
    }
    // serve() sets nonblocking mode before cloning the socket.
    match stream.peek(&mut [0; 1]) {
        Ok(n) => n == 0,
        Err(error) => !matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted),
    }
}
