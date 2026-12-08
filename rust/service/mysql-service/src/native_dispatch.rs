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

use std::ptr;

use sql_session::native_client::{
    NativeColumnType, NativeConnection, NativeConnectionCode as Code,
    NativeConnectionResult as Reply, NativeKeyKind, NativeKeyValue, NativePointColumn,
    NativePointParameter, NativePointRow, NativeTextColumn, NativeTextResult, NativeTextRow,
    StackBounds, TextResultSink,
};

use crate::bridge::ffi::{
    CellKind, ExecuteKind, NioByteView, NioMysqlExecuteParamMeta, NioMysqlFieldView, NioMysqlOkView,
    ResponseStatus, RowProtocol,
};
use crate::capability::{CLIENT_DEPRECATE_EOF, CLIENT_FOUND_ROWS};
use crate::command::{
    self, COM_INIT_DB, COM_PING, COM_QUERY, COM_QUIT, COM_STMT_CLOSE, COM_STMT_EXECUTE,
    COM_STMT_PREPARE,
};
use crate::platform_stack::NativeStackBounds;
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
const UNSIGNED_FLAG: u16 = 32;
const BINARY_FLAG: u16 = 128;
const CHARSET_BINARY: u16 = 63;
pub const CHARSET_UTF8MB4_GENERAL_CI: u16 = 45;
const MYSQL_TYPE_TINY: u32 = 1;
const MYSQL_TYPE_SHORT: u32 = 2;
const MYSQL_TYPE_LONG: u32 = 3;
const MYSQL_TYPE_NULL: u32 = 6;
const MYSQL_TYPE_LONGLONG: u32 = 8;
const MYSQL_TYPE_INT24: u32 = 9;
const MYSQL_TYPE_VAR_STRING: u32 = 253;
const MYSQL_TYPE_STRING: u32 = 254;
const MAX_BUFFERED_REPLY: usize = 16 * 1024 * 1024;

pub(crate) enum NativeCommandAction {
    Sent,
    NoResponse,
    Close,
    TransportError,
}

enum CommandError {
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

pub(crate) fn login_reply(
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
    };
    writer.error(&Reply {
        engine_error: crate::wire_diagnostics::queue_full_code(),
        ..reply_with_code(Code::Engine)
    })
}

/// The session worker owns the request generation and flushes the response.
pub(crate) fn dispatch_native_command(
    connection: &mut NativeConnection,
    handle: &NioConnectionHandle,
    generation: u64,
    body: &[u8],
    stack: &NativeStackBounds,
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
    };
    match dispatch(connection, body, stack, &mut writer) {
        Ok(action) => action,
        Err(CommandError::Sql(reply)) => writer.terminal_error(&reply, initial_sequence),
        Err(CommandError::ResultTooLarge) => {
            writer.terminal_error(&reply_with_code(Code::ResultTooLarge), initial_sequence)
        }
        Err(CommandError::Transport) => NativeCommandAction::TransportError,
    }
}

fn dispatch(
    connection: &mut NativeConnection,
    body: &[u8],
    stack: &NativeStackBounds,
    writer: &mut PacketWriter<'_>,
) -> Result<NativeCommandAction, CommandError> {
    let command =
        command::parse_body(body, writer.caps).ok_or_else(|| sql_error(Code::Unsupported))?;
    let argument = &body[1..];
    match command.command as u8 {
        COM_QUIT => return Ok(NativeCommandAction::Close),
        COM_STMT_CLOSE => {
            connection.native_close_statement(command.scalar0 as u32);
            return Ok(NativeCommandAction::NoResponse);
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
            let mut stream = QueryStream { writer, columns: None, error: None };
            let reply = connection.native_query(
                argument,
                60_000_000,
                config::config::rpc_timeout(),
                StackBounds { low: stack.low, high: stack.high },
                MAX_BUFFERED_REPLY,
                &mut rows,
                &mut stream,
                &mut crate::result_encoder::TextEncoder(MAX_BUFFERED_REPLY),
                listener_port,
            );
            if let Some(error) = stream.error {
                return Err(error);
            }
            let streamed = stream.columns.is_some();
            let reply = check_reply(reply)?;
            writer.status = status_flags(connection);
            if streamed {
                writer.eof()?;
            } else if rows.columns.is_empty() {
                let affected = if writer.caps & CLIENT_FOUND_ROWS != 0 {
                    reply.matched_rows
                } else {
                    reply.affected_rows
                };
                writer.query_ok(affected, connection.statement_insert_id(), connection.warning_count())?;
            } else {
                reply_to_query(writer, rows)?;
            }
        }
        COM_STMT_PREPARE => {
            let mut columns = Vec::new();
            let reply = check_reply(connection.native_prepare(
                argument,
                stack.low,
                stack.high,
                &mut columns,
            ))?;
            writer.status = status_flags(connection);
            reply_to_prepare(writer, reply, &columns)?;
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
            if let Some(reply) = connection.execute_prepared_transaction(statement, tail) {
                check_reply(reply)?;
                writer.status = status_flags(connection);
                writer.ok(0)?;
            } else {
                execute_point(connection, writer, statement, tail)?;
            }
        }
        _ => return Err(sql_error(Code::Unsupported)),
    }
    Ok(NativeCommandAction::Sent)
}

fn execute_point(
    connection: &mut NativeConnection,
    writer: &mut PacketWriter<'_>,
    statement: u32,
    tail: &[u8],
) -> Result<(), CommandError> {
    let mut parameter = NativePointParameter::default();
    check_reply(connection.native_point_parameter(statement, &mut parameter))?;
    let cached = [NioMysqlExecuteParamMeta {
        mysql_type: parameter.mysql_type,
        type_flags: parameter.type_flags,
        reserved: 0,
    }];
    let (values, _) = stmt_execute::parse(tail, 1, &cached[..usize::from(parameter.present)], &[])
        .map_err(|error| {
            sql_error(match error {
                ParseError::ObExtension => Code::Unsupported,
                _ => Code::MalformedExecute,
            })
        })?;
    let value = &values[0];
    let kind = match value.kind {
        kind if kind == ExecuteKind::Null.repr => NativeKeyKind::Null,
        kind if kind == ExecuteKind::I64.repr => NativeKeyKind::Signed,
        kind if kind == ExecuteKind::U64.repr => NativeKeyKind::Unsigned,
        _ => return Err(sql_error(Code::Unsupported)),
    };
    let key = NativeKeyValue {
        kind,
        value: value.value,
    };
    let mut row = NativePointRow {
        found: false,
        is_null: false,
        payload: Vec::new(),
    };
    let mut columns = Vec::new();
    let parameter = NativePointParameter {
        mysql_type: value.mysql_type,
        type_flags: value.type_flags,
        present: true,
    };
    check_reply(connection.native_point_select(
        statement, key, parameter, &mut columns, &mut row, &mut crate::result_encoder::BinaryPointEncoder,
    ))?;
    let [column] = columns.as_slice() else {
        return Err(sql_error(Code::Internal));
    };
    writer.status = status_flags(connection);
    writer.header(1)?;
    writer.field(&text_field(column))?;
    writer.eof()?;
    if row.found {
        writer.row(RowProtocol::Binary, &[cell(row.is_null, &row.payload)])?;
    }
    writer.eof()
}

struct QueryStream<'a, 'conn> {
    writer: &'a mut PacketWriter<'conn>,
    columns: Option<usize>,
    error: Option<CommandError>,
}

impl TextResultSink for QueryStream<'_, '_> {
    fn column(&self, column: sql_session::native_client::SelectColumn) -> Option<NativeTextColumn> {
        crate::result_encoder::wire_column(column)
    }

    fn begin(&mut self, fields: &[NativeTextColumn], in_transaction: bool, autocommit: bool,
        deadline: std::time::Instant) -> bool
    {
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
        self.error = write_text_header(writer, fields).err();
        self.columns = Some(fields.len());
        self.error.is_none()
    }

    fn rows(&mut self, rows: &[NativeTextRow]) -> bool {
        let Some(columns) = self.columns else {
            self.error = Some(CommandError::Transport);
            return false;
        };
        self.error = write_text_rows(self.writer, columns, rows)
            .and_then(|()| self.writer.flush_batch()).err();
        self.error.is_none()
    }
}

fn write_text_header(writer: &mut PacketWriter<'_>, columns: &[NativeTextColumn]) -> Result<(), CommandError> {
    writer.header(columns.len() as u64)?;
    for column in columns {
        writer.field(&text_field(column))?;
    }
    writer.eof()
}

fn write_text_rows(writer: &mut PacketWriter<'_>, columns: usize, rows: &[NativeTextRow])
    -> Result<(), CommandError>
{
    let mut scratch = Vec::with_capacity(columns);
    for row in rows {
        if row.cells.len() != columns {
            return Err(sql_error(Code::Internal));
        }
        scratch.extend(
            row.cells.iter().map(|value| cell(value.is_null, &value.bytes)),
        );
        writer.row(RowProtocol::Text, &scratch)?;
        scratch.clear();
    }
    Ok(())
}

fn reply_to_query(writer: &mut PacketWriter<'_>, rows: NativeTextResult) -> Result<(), CommandError> {
    write_text_header(writer, &rows.columns)?;
    write_text_rows(writer, rows.columns.len(), &rows.rows)?;
    writer.eof()
}

fn reply_to_prepare(
    writer: &mut PacketWriter<'_>,
    reply: Reply,
    columns: &[NativeTextColumn],
) -> Result<(), CommandError> {
    let result_count = if columns.is_empty() {
        reply.count
    } else {
        u16::try_from(columns.len()).map_err(|_| sql_error(Code::Internal))?
    };
    writer.prepare_ok(reply.statement_id, result_count, reply.count)?;

    let mut parameter = field(
        b"?",
        if columns.is_empty() {
            MYSQL_TYPE_VAR_STRING
        } else {
            MYSQL_TYPE_LONGLONG
        },
    );
    parameter.column_length = u16::MAX.into();
    for _ in 0..reply.count {
        writer.field(&parameter)?;
    }
    if reply.count != 0 && writer.caps & CLIENT_DEPRECATE_EOF == 0 {
        writer.eof()?;
    }
    if columns.is_empty() {
        for _ in 0..reply.count {
            writer.field(&parameter)?;
        }
    } else {
        for column in columns {
            writer.field(&text_field(column))?;
        }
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

fn text_field(column: &NativeTextColumn) -> NioMysqlFieldView {
    let mut field = point_field(&column.field);
    field.field_type = match column.kind {
        NativeColumnType::Signed8 => MYSQL_TYPE_TINY,
        NativeColumnType::Signed16 => MYSQL_TYPE_SHORT,
        NativeColumnType::Signed24 => MYSQL_TYPE_INT24,
        NativeColumnType::Signed32 => MYSQL_TYPE_LONG,
        NativeColumnType::Signed64 => MYSQL_TYPE_LONGLONG,
        NativeColumnType::Other => MYSQL_TYPE_NULL,
        NativeColumnType::Utf8mb4CharGeneralCi => MYSQL_TYPE_STRING,
        _ => MYSQL_TYPE_VAR_STRING,
    };
    if column.kind.is_utf8mb4() {
        field.charset = CHARSET_UTF8MB4_GENERAL_CI;
    }
    if column.kind != NativeColumnType::Varbinary {
        field.flags &= !BINARY_FLAG;
    }
    if column.is_unsigned {
        field.flags |= UNSIGNED_FLAG;
    }
    field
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
        drop(guard);
        self.error(result)
    }

    fn flush_batch(&mut self) -> Result<(), CommandError> {
        let handle = ptr::from_ref(self.handle).cast_mut();
        match unsafe { nio_response_flush(handle, self.generation, 0) } {
            ResponseStatus::Ok => Ok(()),
            _ => Err(CommandError::Transport),
        }
    }

    fn error(&mut self, result: &Reply) -> NativeCommandAction {
        let diagnostic = wire_diagnostic(result);
        match self.write(|handle, generation, len| unsafe {
            nio_response_append_error(
                handle,
                generation,
                diagnostic.number,
                diagnostic.state.as_ptr().cast(),
                diagnostic.state.len() as i64,
                diagnostic.message.as_ptr().cast(),
                diagnostic.message.len() as i64,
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
        let status = self.status;
        self.write(|handle, generation, len| unsafe {
            nio_response_append_eof(handle, generation, EOF_PACKET_MARKER, 0, status, len)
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
            _ => Err(CommandError::Transport),
        }
    }
}
