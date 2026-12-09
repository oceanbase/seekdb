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

use std::{collections::HashMap, io, net::TcpStream};

use mysql_wire::prepared::{self, ExecuteError, ParameterType};
use row_data::ColumnDesc;
use sql_engine::SelectColumn;
use sql_types::{BinaryStringType, CollationCoercibility, SqlType};

use super::{encode_column, execute_query, send_eof, send_message, MAX_REQUEST};
use crate::session::{QueryError, Session};

const MAX_STATEMENTS: usize = 16_382;

#[derive(Default)]
pub(super) struct Statements {
    last_id: u32,
    entries: HashMap<u32, Statement>,
    buffered_bytes: usize,
}

struct Statement {
    sql: Box<[u8]>,
    database: String,
    parameter_count: usize,
    client_types: Vec<ParameterType>,
    long_data: HashMap<usize, Vec<u8>>,
    long_bytes: usize,
    long_error: Option<QueryError>,
}

impl Statements {
    pub(super) fn prepare(
        &mut self,
        stream: &mut TcpStream,
        sequence: u8,
        session: &Session<'_>,
        sql: &[u8],
    ) -> io::Result<()> {
        let Some(id) = self
            .last_id
            .checked_add(1)
            .filter(|_| self.entries.len() < MAX_STATEMENTS)
        else {
            return QueryError::TooManyStatements.send(stream, sequence);
        };
        let Some(bytes) = self
            .buffered_bytes
            .checked_add(sql.len())
            .filter(|&size| size <= MAX_REQUEST)
        else {
            return QueryError::PacketTooLarge.send(stream, sequence);
        };
        let metadata = match session.describe_prepared(sql) {
            Ok(metadata) => metadata,
            Err(error) => return error.send(stream, sequence),
        };
        let Ok(column_count) = u16::try_from(metadata.columns.len()) else {
            return QueryError::Unsupported.send(stream, sequence);
        };
        let parameter_count = metadata.parameters.len() as u16;
        let mut reply = vec![0];
        reply.extend_from_slice(&id.to_le_bytes());
        reply.extend_from_slice(&column_count.to_le_bytes());
        reply.extend_from_slice(&parameter_count.to_le_bytes());
        reply.extend_from_slice(&[0, 0, 0]);
        let mut sequence = send_message(stream, sequence, &reply)?;
        let mut payload = Vec::new();
        for ty in &metadata.parameters {
            let column = parameter_column(*ty);
            payload.clear();
            encode_column(&mut payload, &column);
            sequence = send_message(stream, sequence, &payload)?;
        }
        if parameter_count != 0 {
            sequence = send_eof(stream, sequence, session.status())?;
        }
        for column in &metadata.columns {
            payload.clear();
            encode_column(&mut payload, column);
            sequence = send_message(stream, sequence, &payload)?;
        }
        if column_count != 0 {
            send_eof(stream, sequence, session.status())?;
        }
        self.last_id = id;
        self.buffered_bytes = bytes;
        self.entries.insert(
            id,
            Statement {
                sql: sql.into(),
                database: session.database().to_owned(),
                parameter_count: metadata.parameters.len(),
                client_types: Vec::new(),
                long_data: HashMap::new(),
                long_bytes: 0,
                long_error: None,
            },
        );
        Ok(())
    }

    pub(super) fn execute(
        &mut self,
        stream: &mut TcpStream,
        sequence: u8,
        session: &mut Session<'_>,
        body: &[u8],
    ) -> io::Result<()> {
        let (id, body) = match statement_id(body) {
            Ok(value) => value,
            Err(error) => return error.send(stream, sequence),
        };
        let Some(statement) = self.entries.get_mut(&id) else {
            return QueryError::UnknownStatement.send(stream, sequence);
        };
        let long_data = std::mem::take(&mut statement.long_data);
        self.buffered_bytes -= std::mem::take(&mut statement.long_bytes);
        if let Some(error) = statement.long_error.take() {
            return error.send(stream, sequence);
        }
        let parameters = match prepared::execute(
            body,
            statement.parameter_count,
            &mut statement.client_types,
            |slot| long_data.get(&slot).map(Vec::as_slice),
        ) {
            Ok(parameters) => Ok(parameters),
            Err(ExecuteError::Malformed) => Err(QueryError::MalformedExecute),
            Err(ExecuteError::Unsupported) => Err(QueryError::Unsupported),
        };
        match parameters {
            Ok(parameters) => execute_query(
                stream,
                sequence,
                session,
                &statement.sql,
                Some((&statement.database, &parameters)),
            ),
            Err(error) => error.send(stream, sequence),
        }
    }

    pub(super) fn reset(&mut self, body: &[u8]) -> Result<(), QueryError> {
        let (id, []) = statement_id(body)? else {
            return Err(QueryError::MalformedExecute);
        };
        let statement = self
            .entries
            .get_mut(&id)
            .ok_or(QueryError::UnknownStatement)?;
        self.buffered_bytes -= std::mem::take(&mut statement.long_bytes);
        statement.long_data.clear();
        statement.long_error = None;
        Ok(())
    }

    pub(super) fn close(&mut self, body: &[u8]) {
        if let Ok((id, [])) = statement_id(body) {
            if let Some(statement) = self.entries.remove(&id) {
                self.buffered_bytes -= statement.sql.len() + statement.long_bytes;
            }
        }
    }

    pub(super) fn long_data(&mut self, body: &[u8]) {
        let Ok((id, body)) = statement_id(body) else {
            return;
        };
        let Some(statement) = self.entries.get_mut(&id) else {
            return;
        };
        if statement.long_error.is_some() {
            return;
        }
        let Some((slot, data)) = body.split_at_checked(2) else {
            statement.long_error = Some(QueryError::MalformedExecute);
            return;
        };
        let slot = usize::from(u16::from_le_bytes(slot.try_into().expect("fixed width")));
        if slot >= statement.parameter_count {
            statement.long_error = Some(QueryError::MalformedExecute);
            return;
        }
        let Some(total) = self
            .buffered_bytes
            .checked_add(data.len())
            .filter(|&size| size <= MAX_REQUEST)
        else {
            statement.long_error = Some(QueryError::PacketTooLarge);
            return;
        };
        statement
            .long_data
            .entry(slot)
            .or_default()
            .extend_from_slice(data);
        statement.long_bytes += data.len();
        self.buffered_bytes = total;
    }
}

fn statement_id(body: &[u8]) -> Result<(u32, &[u8]), QueryError> {
    let (id, rest) = body
        .split_at_checked(4)
        .ok_or(QueryError::MalformedExecute)?;
    Ok((
        u32::from_le_bytes(id.try_into().expect("fixed width")),
        rest,
    ))
}

fn parameter_column(ty: Option<SqlType>) -> SelectColumn {
    SelectColumn {
        descriptor: ColumnDesc {
            ty: ty.unwrap_or(SqlType::Varbinary(BinaryStringType {
                max_bytes: BinaryStringType::MAX_VARBINARY_BYTES,
                coercibility: CollationCoercibility::Coercible,
            })),
            nullable: true,
        },
        display_length: None,
        computed: true,
        primary_key: false,
        database: Vec::new(),
        table: Vec::new(),
        original_table: Vec::new(),
        name: b"?".to_vec(),
        original_name: Vec::new(),
    }
}
