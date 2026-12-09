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
//! Native MySQL command dispatch and reply metadata.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::ptr;
use std::time::Instant;

use sql_types::CharacterSet;

use sql_session::native_client::{
    StatementReply,
    NativeColumnType, NativeConnection, NativeConnectionCode as Code,
    NativeConnectionResult as Reply, NativePointColumn,
    NativeTextColumn, NativeTextResult, NativeTextRow,
    QueryBatches, QueryResultSink, SelectColumn, StackBounds, StatementTime, QUERY_INTERRUPTED,
};

use sql_session::native_transaction::ExecutionError;

use crate::bridge::ffi::{
    CellKind, ExecuteKind, NioByteView, NioMysqlExecuteParamMeta, NioMysqlFieldView, NioMysqlOkView,
    ResponseStatus, RowProtocol,
};
use crate::capability::{CLIENT_DEPRECATE_EOF, CLIENT_FOUND_ROWS};
use crate::command::{
    self, COM_INIT_DB, COM_PING, COM_QUERY, COM_QUIT, COM_STMT_CLOSE, COM_STMT_EXECUTE,
    COM_STMT_PREPARE, COM_STMT_RESET,
};
use crate::platform_stack::NativeStackBounds;
use crate::result_encoder::{EncodedCell, ResultEncoder};
use crate::response_api::{
    nio_response_append_eof, nio_response_append_error, nio_response_append_field,
    nio_response_append_ok, nio_response_append_prepare_ok, nio_response_append_result_header,
    nio_response_append_row, nio_response_flush,
};
use crate::stmt_execute::{self, ParseError};
use crate::wire_diagnostics::wire_diagnostic;
use crate::{NioConnectionHandle, NioMysqlCellView, NioMysqlRowView};

const SERVER_STATUS_IN_TRANS: u16 = 1;
pub(crate) const SERVER_STATUS_AUTOCOMMIT: u16 = 2;
const EOF_PACKET_MARKER: u8 = 0xfe;
const NOT_NULL_FLAG: u16 = 1;
const PRI_KEY_FLAG: u16 = 2;
const PART_KEY_FLAG: u16 = 16_384;
const UNSIGNED_FLAG: u16 = 32;
const BINARY_FLAG: u16 = 128;
const TIMESTAMP_FLAG: u16 = 1024;
const CHARSET_BINARY: u16 = 63;
pub const CHARSET_UTF8MB4_GENERAL_CI: u16 = 45;
const MYSQL_TYPE_TINY: u32 = 1;
const MYSQL_TYPE_SHORT: u32 = 2;
const MYSQL_TYPE_LONG: u32 = 3;
const MYSQL_TYPE_NULL: u32 = 6;
const MYSQL_TYPE_LONGLONG: u32 = 8;
const MYSQL_TYPE_INT24: u32 = 9;
const MYSQL_TYPE_DATETIME: u32 = 12;
const MYSQL_TYPE_TIMESTAMP: u32 = 7;
const MYSQL_TYPE_NEWDECIMAL: u32 = 246;
const MYSQL_TYPE_VAR_STRING: u32 = 253;
const MYSQL_TYPE_STRING: u32 = 254;
const MAX_BUFFERED_REPLY: usize = 16 * 1024 * 1024;

pub(crate) enum NativeCommandAction {
    Sent,
    NoResponse,
    RetryWrite,
    Close,
    TransportError,
}

enum CommandError {
    RetryWrite,
    Sql(Reply),
    ResultTooLarge,
    Transport,
}

fn sql_error(code: Code) -> CommandError {
    CommandError::Sql(reply_with_code(code))
}

pub(crate) fn reply_with_code(code: Code) -> Reply {
    Reply {
        code,
        engine_error: 0,
        error_message: Vec::new(),
        statement_id: 0,
        count: 0,
        affected_rows: 0,
        matched_rows: 0,
    }
}

fn check_reply(reply: Reply) -> Result<Reply, CommandError> {
    if reply.code == Code::Ok {
        Ok(reply)
    } else {
        Err(CommandError::Sql(reply))
    }
}

#[cfg(feature = "native-network")]
use crate::native_listener::native_listener_port as listener_port;

#[cfg(feature = "memory-transport")]
fn listener_port() -> u16 {
    0
}

pub(crate) fn status_flags(connection: &NativeConnection) -> u16 {
    u16::from(connection.native_in_transaction()) * SERVER_STATUS_IN_TRANS
        | u16::from(connection.native_autocommit()) * SERVER_STATUS_AUTOCOMMIT
}

pub(crate) fn status_reply(
    handle: &NioConnectionHandle,
    generation: u64,
    accepted: Result<u16, Reply>,
) -> NativeCommandAction {
    let caps = handle
        .conn
        .raw_caps
        .load(std::sync::atomic::Ordering::Acquire);
    let mut writer = PacketWriter {
        handle,
        generation,
        caps,
        status: 0,
        result_charset: None,
    };
    match accepted {
        Ok(status) => {
            writer.status = status;
            if writer.ok(0).is_ok() {
                NativeCommandAction::Sent
            } else {
                NativeCommandAction::TransportError
            }
        }
        Err(error) => writer.error(&error),
    }
}

pub(crate) fn reject_busy(handle: &NioConnectionHandle, generation: u64) -> NativeCommandAction {
    let caps = handle
        .conn
        .raw_caps
        .load(std::sync::atomic::Ordering::Acquire);
    let mut writer = PacketWriter {
        handle,
        generation,
        caps,
        status: 0,
        result_charset: None,
    };
    writer.error(&Reply {
        engine_error: crate::wire_diagnostics::queue_full_code(),
        ..reply_with_code(Code::Engine)
    })
}

/// The session worker owns the request generation and flushes the response.
pub(crate) type PreparedTypes = HashMap<u32, Vec<NioMysqlExecuteParamMeta>>;

pub(crate) fn dispatch_native_command(
    connection: &mut NativeConnection,
    prepared_types: &mut PreparedTypes,
    handle: &NioConnectionHandle,
    generation: u64,
    body: Option<&[u8]>,
    stack: &NativeStackBounds,
    received: StatementTime,
) -> NativeCommandAction {
    let initial_sequence = {
        let mut guard = handle.conn.mu.lock().unwrap();
        if !guard.response.is_active(generation) || !guard.response.batch.is_empty() {
            return NativeCommandAction::TransportError;
        }
        guard.response.buffer_limit = Some(MAX_BUFFERED_REPLY);
        guard.response.next_mysql_seq
    };
    let caps = handle
        .conn
        .raw_caps
        .load(std::sync::atomic::Ordering::Acquire);
    let mut writer = PacketWriter {
        handle,
        generation,
        caps,
        status: 0,
        result_charset: connection.result_charset(),
    };
    let action = match body {
        Some(body) => dispatch(connection, prepared_types, body, stack, received, &mut writer),
        None => {
            let reply = connection.resume_write();
            check_statement_reply(reply)
                .and_then(|reply| write_statement_ok(&mut writer, connection, &reply))
                .map(|()| NativeCommandAction::Sent)
        }
    };
    match action {
        Ok(action) => action,
        Err(CommandError::RetryWrite) => NativeCommandAction::RetryWrite,
        Err(CommandError::Sql(reply)) => writer.terminal_error(&reply, initial_sequence),
        Err(CommandError::ResultTooLarge) => {
            writer.terminal_error(&reply_with_code(Code::ResultTooLarge), initial_sequence)
        }
        Err(CommandError::Transport) => NativeCommandAction::TransportError,
    }
}

fn dispatch(
    connection: &mut NativeConnection,
    prepared_types: &mut PreparedTypes,
    body: &[u8],
    stack: &NativeStackBounds,
    received: StatementTime,
    writer: &mut PacketWriter<'_>,
) -> Result<NativeCommandAction, CommandError> {
    let command =
        command::parse_body(body, writer.caps).ok_or_else(|| sql_error(Code::Unsupported))?;
    let argument = &body[1..];
    match command.command as u8 {
        COM_QUIT => return Ok(NativeCommandAction::Close),
        COM_STMT_CLOSE => {
            connection.native_close_statement(command.scalar0 as u32);
            prepared_types.remove(&(command.scalar0 as u32));
            return Ok(NativeCommandAction::NoResponse);
        }
        COM_STMT_RESET => {
            let id = command.scalar0 as u32;
            connection.prepared_parameter_count(id).ok_or_else(|| sql_error(Code::UnknownStatement))?;
            writer.status = status_flags(connection);
            writer.ok(0)?;
        }
        COM_PING => {
            writer.status = status_flags(connection);
            writer.ok(0)?;
        }
        COM_INIT_DB => {
            check_reply(connection.native_use_database(argument))?;
            writer.status = status_flags(connection);
            writer.ok(0)?;
        }
        COM_QUERY => {
            let mut rows = NativeTextResult {
                columns: Vec::new(),
                rows: Vec::new(),
            };
            let mut stream = QueryStream::new(writer, RowProtocol::Text);
            let reply = connection.native_query(
                argument,
                60_000_000,
                config::config::rpc_timeout(),
                StackBounds { low: stack.low, high: stack.high },
                received,
                &mut rows,
                &mut stream,
                listener_port,
            );
            if let Some(error) = stream.error {
                return Err(error);
            }
            let streamed = stream.started;
            let reply = check_statement_reply(reply)?;
            writer.status = status_flags(connection);
            if streamed {
                writer.result_end(connection.warning_count())?;
            } else if rows.columns.is_empty() {
                write_statement_ok(writer, connection, &reply)?;
            } else {
                reply_to_query(writer, rows)?;
            }
        }
        COM_STMT_PREPARE => {
            let mut columns = Vec::new();
            let mut parameters = Vec::new();
            let reply = check_reply(connection.native_prepare(
                argument,
                StackBounds { low: stack.low, high: stack.high },
                &mut parameters,
                |schema| match schema.iter().map(crate::result_encoder::wire_column).collect() {
                    Some(fields) => { columns = fields; true }
                    None => false,
                },
            ))?;
            writer.status = status_flags(connection);
            if let Err(error) = reply_to_prepare(writer, &reply, &columns, &parameters) {
                connection.native_close_statement(reply.statement_id);
                return Err(error);
            }
        }
        COM_STMT_EXECUTE => {
            if command.scalar2 != 0 || command.scalar1 != 1 {
                return Err(sql_error(Code::Unsupported));
            }
            // Command, statement id, flags and iteration count precede the parameters.
            let tail = body
                .get(10..)
                .ok_or_else(|| sql_error(Code::MalformedExecute))?;
            let statement = command.scalar0 as u32;
            execute_prepared(
                connection, prepared_types, writer, statement, tail, StackBounds { low: stack.low, high: stack.high }, received,
            )?;
        }
        _ => return Err(sql_error(Code::Unsupported)),
    }
    Ok(NativeCommandAction::Sent)
}

fn execute_prepared(
    connection: &mut NativeConnection,
    prepared_types: &mut PreparedTypes,
    writer: &mut PacketWriter<'_>,
    statement: u32,
    tail: &[u8],
    bounds: StackBounds,
    received: StatementTime,
) -> Result<(), CommandError> {
    use row_data::Value;
    let count = connection.prepared_parameter_count(statement)
        .ok_or_else(|| sql_error(Code::UnknownStatement))?;
    let cached = prepared_types.get(&statement).map_or(&[][..], Vec::as_slice);
    let (values, parse) = stmt_execute::parse(tail, usize::from(count), cached, &[])
        .map_err(|error| sql_error(match error {
            ParseError::ObExtension => Code::Unsupported,
            _ => Code::MalformedExecute,
        }))?;
    if parse.new_params_bound_flag == 1 {
        prepared_types.insert(statement, values.iter().map(|value| NioMysqlExecuteParamMeta {
            mysql_type: value.mysql_type,
            type_flags: value.type_flags,
            reserved: 0,
        }).collect());
    }
    let parameters = values.iter().map(|value| {
        Ok(match value.kind {
            kind if kind == ExecuteKind::Null.repr => Value::Null,
            kind if kind == ExecuteKind::I64.repr => Value::Signed(value.value as i64),
            kind if kind == ExecuteKind::U64.repr => Value::Unsigned(value.value),
            kind if kind == ExecuteKind::Bytes.repr => {
                let start = value.value_off as usize;
                let bytes = &tail[start..start + value.value_len as usize];
                if matches!(value.mysql_type, 249..=252) {
                    Value::Binary(bytes.into())
                } else {
                    connection.decode_text_parameter(bytes).map_err(CommandError::Sql)?
                }
            }
            kind if kind == ExecuteKind::Datetime.repr || kind == ExecuteKind::Timestamp.repr => {
                let calendar = row_data::CalendarDateTime {
                    date: row_data::CalendarDate { year: value.year, month: value.month, day: value.day },
                    hour: value.hour, minute: value.minute, second: value.second,
                    microsecond: value.microseconds,
                };
                let epoch = calendar.to_epoch().map_err(|_| CommandError::Sql(Reply {
                    engine_error: -4219,
                    ..reply_with_code(Code::Engine)
                }))?;
                Value::Temporal(row_data::Temporal::DateTime(epoch))
            }
            _ => return Err(sql_error(Code::Unsupported)),
        })
    }).collect::<Result<Vec<_>, _>>()?;

    let mut stream = QueryStream::new(writer, RowProtocol::Binary);
    let reply = connection.native_execute_prepared(statement, parameters, bounds, received, &mut stream);
    if let Some(error) = stream.error {
        return Err(error);
    }
    let streamed = stream.started;
    let reply = check_statement_reply(reply)?;
    if streamed {
        writer.status = status_flags(connection);
        writer.result_end(connection.warning_count())
    } else {
        write_statement_ok(writer, connection, &reply)
    }
}

fn check_statement_reply(reply: StatementReply) -> Result<Reply, CommandError> {
    match reply {
        StatementReply::Complete(reply) => check_reply(reply),
        StatementReply::RetryWrite => Err(CommandError::RetryWrite),
    }
}

fn write_statement_ok(
    writer: &mut PacketWriter<'_>, connection: &NativeConnection, reply: &Reply,
) -> Result<(), CommandError> {
    writer.status = status_flags(connection);
    let affected = if writer.caps & CLIENT_FOUND_ROWS != 0 { reply.matched_rows } else { reply.affected_rows };
    writer.query_ok(affected, connection.statement_insert_id(), connection.warning_count())
}

struct QueryStream<'a, 'conn> {
    writer: &'a mut PacketWriter<'conn>,
    fields: Vec<NativeTextColumn>,
    started: bool,
    protocol: RowProtocol,
    error: Option<CommandError>,
}

impl<'a, 'conn> QueryStream<'a, 'conn> {
    fn new(writer: &'a mut PacketWriter<'conn>, protocol: RowProtocol) -> Self {
        Self { writer, protocol, fields: Vec::new(), started: false, error: None }
    }
}

impl QueryResultSink for QueryStream<'_, '_> {
    fn describe(&mut self, columns: &[SelectColumn]) -> bool {
        let Some(fields) = columns.iter().map(crate::result_encoder::wire_column).collect() else {
            return false;
        };
        self.fields = fields;
        true
    }

    fn begin(&mut self, in_transaction: bool, autocommit: bool, deadline: Instant) -> bool {
        let writer = &mut self.writer;
        {
            let mut guard = writer.handle.conn.mu.lock().unwrap();
            if !guard.response.is_active(writer.generation) || !guard.response.batch.is_empty() {
                self.error = Some(CommandError::Transport);
                return false;
            }
            guard.response.buffer_limit = None;
            guard.response.write_deadline = Some(deadline);
        }
        writer.status = u16::from(in_transaction) * SERVER_STATUS_IN_TRANS
            | u16::from(autocommit) * SERVER_STATUS_AUTOCOMMIT;
        self.error = write_text_header(writer, &self.fields).err();
        self.started = self.error.is_none();
        self.started
    }

    fn consume(
        &mut self,
        mut batches: QueryBatches<'_, ExecutionError>,
        in_transaction: bool,
        autocommit: bool,
        deadline: Instant,
        time_zone: Option<&dyn row_data::TimestampTimeZone>,
    ) -> Result<bool, ExecutionError> {
        if batches.layout().len() != self.fields.len() {
            return Err(ExecutionError::InvalidHandle);
        }
        let row_upper_bound = self.fields.iter().fold(std::mem::size_of::<Vec<EncodedCell>>(), |bytes, field| {
            bytes.saturating_add(std::mem::size_of::<EncodedCell>())
                .saturating_add((field.field.size as usize).max(26))
        });
        let max_rows = NonZeroUsize::new((MAX_BUFFERED_REPLY / row_upper_bound).clamp(1, 64)).unwrap();
        let binary = self.protocol.repr == RowProtocol::Binary.repr;
        let encoder = ResultEncoder { budget: MAX_BUFFERED_REPLY, binary };
        let interrupted = ExecutionError::Engine(QUERY_INTERRUPTED);
        let mut scratch = Vec::with_capacity(self.fields.len());
        while let Some(batch) = batches.next_batch(max_rows)? {
            let rows = batch.into_iter().map(|row| encoder.encode(&self.fields, row, time_zone))
                .collect::<Result<Vec<_>, _>>()?;
            if !self.started && !self.begin(in_transaction, autocommit, deadline) {
                return Err(interrupted);
            }
            self.error = (|| {
                for row in &rows {
                    for (value, field) in row.iter().zip(&self.fields) {
                        scratch.push(result_cell(value, field.kind)?);
                    }
                    self.writer.row(self.protocol, &scratch)?;
                    scratch.clear();
                }
                self.writer.flush_batch()
            })().err();
            if self.error.is_some() {
                return Err(interrupted);
            }
        }
        Ok(self.started)
    }
}

fn write_text_header(writer: &mut PacketWriter<'_>, columns: &[NativeTextColumn]) -> Result<(), CommandError> {
    writer.header(columns.len() as u64)?;
    for column in columns {
        writer.field(&text_field(column, writer.result_charset))?;
    }
    writer.eof()
}

fn write_rows(writer: &mut PacketWriter<'_>, columns: usize, rows: &[NativeTextRow]) -> Result<(), CommandError> {
    let mut scratch = Vec::with_capacity(columns);
    for row in rows {
        if row.cells.len() != columns {
            return Err(sql_error(Code::Internal));
        }
        scratch.extend(row.cells.iter().map(|value| cell(value.is_null, &value.bytes)));
        writer.row(RowProtocol::Text, &scratch)?;
        scratch.clear();
    }
    Ok(())
}

fn reply_to_query(writer: &mut PacketWriter<'_>, rows: NativeTextResult) -> Result<(), CommandError> {
    write_text_header(writer, &rows.columns)?;
    write_rows(writer, rows.columns.len(), &rows.rows)?;
    writer.eof()
}

fn reply_to_prepare(
    writer: &mut PacketWriter<'_>,
    reply: &Reply,
    columns: &[NativeTextColumn],
    parameters: &[Option<sql_types::SqlType>],
) -> Result<(), CommandError> {
    let result_count = u16::try_from(columns.len()).map_err(|_| sql_error(Code::Internal))?;
    writer.prepare_ok(reply.statement_id, result_count, reply.count)?;

    for ty in parameters {
        let mut parameter = field(b"?", MYSQL_TYPE_VAR_STRING);
        if let Some(wire) = ty.and_then(crate::result_encoder::wire_type) {
            parameter.field_type = mysql_type(wire.kind);
            parameter.column_length = wire.size;
            parameter.charset = wire.collation;
            parameter.decimals = wire.decimals;
            if wire.is_unsigned {
                parameter.flags |= UNSIGNED_FLAG;
            }
        } else {
            parameter.column_length = u16::MAX.into();
        }
        writer.field(&parameter)?;
    }
    if reply.count != 0 && writer.caps & CLIENT_DEPRECATE_EOF == 0 {
        writer.eof()?;
    }
    for column in columns {
        writer.field(&text_field(column, writer.result_charset))?;
    }
    if result_count != 0 && writer.caps & CLIENT_DEPRECATE_EOF == 0 {
        writer.eof()?;
    }
    Ok(())
}

fn bytes(value: &[u8]) -> NioByteView {
    NioByteView {
        data: value.as_ptr().cast(),
        len: value.len() as i64,
    }
}

fn field(name: &[u8], field_type: u32) -> NioMysqlFieldView {
    NioMysqlFieldView {
        schema: bytes(b""),
        table: bytes(b""),
        org_table: bytes(b""),
        name: bytes(name),
        org_name: bytes(b""),
        type_owner: bytes(b""),
        type_name: bytes(b""),
        column_length: 0,
        charset: CHARSET_UTF8MB4_GENERAL_CI,
        flags: 0,
        field_type,
        default_type: u16::MAX.into(),
        decimals: u8::MAX,
        reserved: [0; 7],
    }
}

fn point_field(column: &NativePointColumn) -> NioMysqlFieldView {
    let mut field = field(&column.name, MYSQL_TYPE_VAR_STRING);
    field.schema = bytes(&column.database);
    field.table = bytes(&column.table);
    field.org_table = bytes(&column.original_table);
    field.org_name = bytes(&column.original_name);
    field.column_length = column.size;
    field.charset = CHARSET_BINARY;
    field.flags = BINARY_FLAG | if column.nullable { 0 } else { NOT_NULL_FLAG };
    field
}

fn mysql_type(kind: NativeColumnType) -> u32 {
    match kind {
        NativeColumnType::Signed8 => MYSQL_TYPE_TINY,
        NativeColumnType::Signed16 => MYSQL_TYPE_SHORT,
        NativeColumnType::Signed24 => MYSQL_TYPE_INT24,
        NativeColumnType::Signed32 => MYSQL_TYPE_LONG,
        NativeColumnType::Signed64 => MYSQL_TYPE_LONGLONG,
        NativeColumnType::Other => MYSQL_TYPE_NULL,
        NativeColumnType::DecimalResult => MYSQL_TYPE_NEWDECIMAL,
        NativeColumnType::DateTimeResult => MYSQL_TYPE_DATETIME,
        NativeColumnType::Timestamp => MYSQL_TYPE_TIMESTAMP,
        NativeColumnType::Utf8mb4CharGeneralCi => MYSQL_TYPE_STRING,
        _ => MYSQL_TYPE_VAR_STRING,
    }
}

fn text_field(column: &NativeTextColumn, charset: Option<CharacterSet>) -> NioMysqlFieldView {
    let mut field = point_field(&column.field);
    field.field_type = mysql_type(column.kind);
    field.decimals = column.decimals;
    if column.collation != 0 {
        field.charset = column.collation;
    } else if column.kind.is_utf8mb4() {
        field.charset = CHARSET_UTF8MB4_GENERAL_CI;
    }
    if !column.is_binary
        && !matches!(column.kind, NativeColumnType::Varbinary | NativeColumnType::DateTimeResult | NativeColumnType::Timestamp)
    {
        field.flags &= !BINARY_FLAG;
    }
    if column.is_unsigned {
        field.flags |= UNSIGNED_FLAG;
    }
    if column.is_primary_key {
        field.flags |= PRI_KEY_FLAG | PART_KEY_FLAG;
    }
    if column.kind == NativeColumnType::Timestamp {
        field.flags |= TIMESTAMP_FLAG;
    }
    if charset == Some(CharacterSet::Binary) && column.kind.is_utf8mb4() {
        field.charset = CHARSET_BINARY;
    }
    field
}

fn result_cell(value: &EncodedCell, kind: NativeColumnType) -> Result<NioMysqlCellView, CommandError> {
    let mut output = cell(false, b"");
    match value {
        EncodedCell::Null => output.kind = CellKind::Null.repr,
        EncodedCell::Bytes(value) => output.bytes = bytes(value),
        EncodedCell::Integer(value) => {
            output.kind = match kind {
                NativeColumnType::Signed8 => CellKind::I8,
                NativeColumnType::Signed16 => CellKind::I16,
                NativeColumnType::Signed24 | NativeColumnType::Signed32 => CellKind::I32,
                NativeColumnType::Signed64 => CellKind::I64,
                _ => return Err(sql_error(Code::Internal)),
            }.repr;
            output.value = *value;
        }
        EncodedCell::DateTime(value) => {
            output.kind = CellKind::Datetime.repr;
            output.year = value.date.year;
            output.month = value.date.month;
            output.day = value.date.day;
            output.hour = value.hour;
            output.minute = value.minute;
            output.second = value.second;
            output.microseconds = value.microsecond;
        }
    }
    Ok(output)
}

fn cell(is_null: bool, value: &[u8]) -> NioMysqlCellView {
    NioMysqlCellView {
        bytes: bytes(if is_null { b"" } else { value }),
        kind: if is_null {
            CellKind::Null.repr
        } else {
            CellKind::LenencBytes.repr
        },
        value: 0,
        days: 0,
        microseconds: 0,
        year: 0,
        month: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        flags: 0,
        bit_len: 0,
        reserved: [0; 6],
    }
}

struct PacketWriter<'a> {
    handle: &'a NioConnectionHandle,
    generation: u64,
    caps: u32,
    status: u16,
    result_charset: Option<CharacterSet>,
}

impl PacketWriter<'_> {
    fn terminal_error(&mut self, result: &Reply, initial_sequence: u8) -> NativeCommandAction {
        let mut guard = self.handle.conn.mu.lock().unwrap();
        if !guard.response.is_active(self.generation) {
            return NativeCommandAction::TransportError;
        }
        if !guard.response.published {
            guard.response.clear_batch();
            guard.response.next_mysql_seq = initial_sequence;
        }
        guard.response.query_cancelled = None;
        drop(guard);
        self.error(result)
    }

    fn flush_batch(&mut self) -> Result<(), CommandError> {
        let handle = ptr::from_ref(self.handle).cast_mut();
        match unsafe { nio_response_flush(handle, self.generation, 0) } {
            ResponseStatus::Ok => Ok(()),
            ResponseStatus::QueryCancelled => Err(CommandError::Sql(query_cancelled_reply())),
            _ => Err(CommandError::Transport),
        }
    }

    fn error(&mut self, result: &Reply) -> NativeCommandAction {
        let diagnostic = wire_diagnostic(result);
        let message = if result.error_message.is_empty() {
            diagnostic.message
        } else {
            &result.error_message
        };
        match self.write(|handle, generation, len| unsafe {
            nio_response_append_error(
                handle,
                generation,
                diagnostic.number,
                diagnostic.state.as_ptr().cast(),
                diagnostic.state.len() as i64,
                message.as_ptr().cast(),
                message.len() as i64,
                len,
            )
        }) {
            Ok(()) => NativeCommandAction::Sent,
            Err(_) => NativeCommandAction::TransportError,
        }
    }

    fn ok(&mut self, affected_rows: u64) -> Result<(), CommandError> {
        self.query_ok(affected_rows, 0, 0)
    }

    fn query_ok(&mut self, affected_rows: u64, insert_id: u64, warnings: u16) -> Result<(), CommandError> {
        let view = NioMysqlOkView {
            affected_rows,
            last_insert_id: insert_id,
            capability_flags: self.caps,
            behavior_flags: 0,
            status_flags: self.status,
            warnings,
            reserved: 0,
            message: bytes(b""),
            changed_schema: bytes(b""),
            system_vars: ptr::null(),
            system_var_count: 0,
            user_vars: ptr::null(),
            user_var_count: 0,
        };
        self.write(|handle, generation, len| unsafe {
            nio_response_append_ok(handle, generation, &view, len)
        })
    }

    fn header(&mut self, columns: u64) -> Result<(), CommandError> {
        self.write(|handle, generation, len| unsafe {
            nio_response_append_result_header(handle, generation, columns, len)
        })
    }

    fn field(&mut self, field: &NioMysqlFieldView) -> Result<(), CommandError> {
        self.write(|handle, generation, len| unsafe {
            nio_response_append_field(handle, generation, field, len)
        })
    }

    fn eof(&mut self) -> Result<(), CommandError> {
        self.result_end(0)
    }

    fn result_end(&mut self, warnings: u16) -> Result<(), CommandError> {
        let status = self.status;
        self.write(|handle, generation, len| unsafe {
            nio_response_append_eof(handle, generation, EOF_PACKET_MARKER, warnings, status, len)
        })
    }

    fn prepare_ok(&mut self, id: u32, columns: u16, parameters: u16) -> Result<(), CommandError> {
        self.write(|handle, generation, len| unsafe {
            nio_response_append_prepare_ok(handle, generation, id, columns, parameters, 0, len)
        })
    }

    fn row(
        &mut self,
        protocol: RowProtocol,
        cells: &[NioMysqlCellView],
    ) -> Result<(), CommandError> {
        let view = NioMysqlRowView {
            cells: cells.as_ptr(),
            cell_count: cells.len() as i64,
            protocol: protocol.repr,
            reserved: 0,
        };
        self.write(|handle, generation, len| unsafe {
            nio_response_append_row(handle, generation, &view, len)
        })
    }

    fn write(
        &mut self,
        append: impl FnOnce(*mut NioConnectionHandle, u64, *mut i64) -> ResponseStatus,
    ) -> Result<(), CommandError> {
        let mut len = 0;
        match append(
            ptr::from_ref(self.handle).cast_mut(),
            self.generation,
            &mut len,
        ) {
            ResponseStatus::Ok => Ok(()),
            ResponseStatus::LimitExceeded => Err(CommandError::ResultTooLarge),
            ResponseStatus::QueryCancelled => Err(CommandError::Sql(query_cancelled_reply())),
            _ => Err(CommandError::Transport),
        }
    }
}

fn query_cancelled_reply() -> Reply {
    Reply { engine_error: QUERY_INTERRUPTED, ..reply_with_code(Code::Engine) }
}
