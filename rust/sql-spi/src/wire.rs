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

//! Versioned, owned messages. No reference to a Session, Plan or interpreter
//! frame is ever placed into component memory.
use super::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sql_types::{
    SqlType,
    postgres::routines::OutputBinding,
    query::{CursorMotion, Span},
};

// Stored SQL type descriptors omit default fields. Use named MessagePack
// maps on both sides so omission never shifts a subsequent field.
fn write(target: &mut Vec<u8>, value: &impl Serialize) -> Result<()> {
    value
        .serialize(
            &mut rmp_serde::Serializer::new(target)
                .with_struct_map()
                .with_bytes(rmp_serde::config::BytesMode::ForceIterables),
        )
        .map_err(|_| sql_error::invalid_row())
}

pub fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    write(&mut bytes, value)?;
    Ok(bytes)
}

pub fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    let mut reader = std::io::Cursor::new(data);
    let value = rmp_serde::from_read(&mut reader).map_err(|_| sql_error::invalid_row())?;
    if reader.position() != data.len() as u64 {
        return Err(sql_error::invalid_row());
    }
    Ok(value)
}

#[derive(Serialize, Deserialize)]
pub struct Failure(pub Diagnostic, pub Option<usize>);
impl Failure {
    pub fn from_error(error: Error) -> Self {
        if let Some(d) = error.downcast_ref::<sql_error::LocatedDiagnostic>() {
            return Self(d.diagnostic.clone(), Some(d.offset));
        }
        Self(
            Diagnostic::from_error(&error).cloned().unwrap_or_else(|| {
                Diagnostic::error(sql_error::SqlState::INTERNAL_ERROR, error.to_string())
            }),
            None,
        )
    }
    pub fn error(self) -> Error {
        match self.1 {
            Some(offset) => self.0.at_offset(offset).into(),
            None => self.0.into(),
        }
    }
}
pub type Outcome<T> = std::result::Result<T, Box<Failure>>;

// An unbound RECORD is legal in a routine signature. Stored SQL types
// require a known column layout, so represent this case only in the SPI.
#[derive(Serialize, Deserialize)]
enum RoutineResult {
    Record,
    Typed(SqlType),
}

#[derive(Serialize, Deserialize)]
pub struct Routine {
    pub name: String,
    pub source: Vec<u8>,
    pub names: Vec<String>,
    pub args: Vec<SqlType>,
    result: RoutineResult,
    pub returns_set: bool,
    pub outputs: Vec<(String, Oid)>,
    pub bindings: Vec<OutputBinding>,
}
impl From<Definition<'_>> for Routine {
    fn from(d: Definition<'_>) -> Self {
        Self {
            name: d.name.into(),
            source: d.source.into(),
            names: d.names.into(),
            args: d.args.into(),
            result: if d.result.oid() == Oid::RECORD && d.result.record_fields().is_none() {
                RoutineResult::Record
            } else {
                RoutineResult::Typed(d.result.clone())
            },
            returns_set: d.returns_set,
            outputs: d.outputs.into(),
            bindings: d.bindings.into(),
        }
    }
}
impl Routine {
    pub fn definition(&self) -> Definition<'_> {
        Definition {
            name: &self.name,
            source: &self.source,
            names: &self.names,
            args: &self.args,
            result: match &self.result {
                RoutineResult::Record => {
                    static RECORD: SqlType = Oid::RECORD.sql_type();
                    &RECORD
                }
                RoutineResult::Typed(ty) => ty,
            },
            returns_set: self.returns_set,
            outputs: &self.outputs,
            bindings: &self.bindings,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub enum Validate {
    Function(Routine, Span),
    Trigger(Vec<u8>),
    Argument(String, Oid),
    Context(String, usize, String),
    ReturnContext(String, String),
}
#[derive(Serialize, Deserialize)]
pub enum Invoke {
    Function {
        oid: Oid,
        signature: String,
        routine: Routine,
        arguments: Row,
        fields: Option<Vec<(String, Oid)>>,
    },
    Trigger {
        oid: Oid,
        function: String,
        source: Vec<u8>,
        name: String,
        schema: String,
        table: String,
        table_oid: Oid,
        row_type: SqlType,
        columns: Vec<SqlType>,
        operation: String,
        timing: TriggerTiming,
        arguments: Vec<String>,
        old: Option<Row>,
        new: Option<Row>,
    },
}
#[derive(Serialize, Deserialize)]
pub enum Binding {
    Named(Conflict),
    Positional(Vec<(SqlType, ScalarValue)>),
}
#[derive(Serialize, Deserialize)]
pub enum Conflict {
    Error(String),
    Parameter,
    Column,
}
#[derive(Serialize, Deserialize)]
pub enum Callback {
    Fields(String),
    Resolve(Vec<String>),
    Value(usize),
    Name(usize),
    CurrentOf(String),
    Rows(Batch),
    Fetch(Vec<Column>, Option<Row>, u64),
}
#[derive(Serialize, Deserialize)]
pub enum Packet<T> {
    Done(Outcome<T>),
    Ask(Callback),
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    Answer(Vec<u8>),
    Enter,
    Leave(u32, bool),
    Nested,
    FinishNested,
    Notice(Box<Diagnostic>),
    Location(usize, String),
    Context,
    Setting(String),
    Emit(Batch),
    AssignElement(ScalarValue, Oid, Row, ScalarValue),
    Assign(Oid, Oid, ScalarValue),
    CheckDomain(Oid, ScalarValue),
    Prepare(Vec<u8>, Binding, Purpose),
    Execute(Vec<u8>, Binding, Demand, bool),
    Read(u32, Demand),
    Stream(u32, StreamMode),
    Forward(u32),
    Open(u32, String, Vec<u8>, Option<bool>, bool),
    Release(u32),
    Available(String),
    Generate,
    Id(String),
    Fetch(String, u64, CursorMotion, bool),
    Close(String, bool),
    Input(String, Oid, i32),
    Output(ScalarValue, Oid),
    DiagnosticValue(ScalarValue, Oid),
    Record(Row, Vec<SqlType>),
    DeclaredType(String),
    TypeOid(Option<String>, String),
    NamespaceOid(String),
    IsComposite(Oid),
    ColumnType(String, String, String),
    CompositeFields(Oid),
    CompositeSlots(Oid),
    FunctionType(Oid),
    ResolveType(Oid, i32, Oid),
    FormatType(Oid, Option<i32>),
    RangeSubtype(Oid),
    ArrayType(Oid),
    ArrayTypeOid(Oid),
    DomainType(Oid),
    AssignmentCast(Oid, Oid),
    // Keep Prepare and its response unchanged for ordinary plans.
    PrepareExpression(Vec<u8>, Binding),
    /// Reply is Option<ScalarValue>. None expires the binding before execution.
    /// A SQL NULL is a successful Some(ScalarValue::NULL).
    Evaluate(u32, Row),
}

/// A sequence of complete MessagePack rows. A single oversized row travels
/// alone and remains subject to the Store and SQL memory limits.
#[derive(Default, Serialize, Deserialize)]
pub struct Batch {
    count: u32,
    #[serde(with = "serde_bytes")]
    bytes: Vec<u8>,
}
impl Batch {
    const ROWS: u32 = 256;
    const BYTES: usize = 256 * 1024;

    pub fn push(&mut self, row: &Row, mut send: impl FnMut(Self) -> Result<bool>) -> Result<bool> {
        let before = self.bytes.len();
        write(&mut self.bytes, row)?;
        if self.count != 0 && self.bytes.len() > Self::BYTES {
            let last = self.bytes.split_off(before);
            if !self.flush(&mut send)? {
                return Ok(false);
            }
            self.bytes = last;
        }
        self.count += 1;
        if self.count == Self::ROWS || self.bytes.len() >= Self::BYTES {
            self.flush(send)
        } else {
            Ok(true)
        }
    }
    pub fn flush(&mut self, mut send: impl FnMut(Self) -> Result<bool>) -> Result<bool> {
        if self.count == 0 {
            return Ok(true);
        }
        send(std::mem::take(self))
    }
    pub fn receive(self, mut consume: impl FnMut(Row) -> Result<bool>) -> Result<bool> {
        if !(1..=Self::ROWS).contains(&self.count)
            || self.count > 1 && self.bytes.len() > Self::BYTES
        {
            return Err(sql_error::invalid_row());
        }
        let mut input = std::io::Cursor::new(self.bytes.as_slice());
        for _ in 0..self.count {
            let row = rmp_serde::from_read(&mut input).map_err(|_| sql_error::invalid_row())?;
            if !consume(row)? {
                return Ok(false);
            }
        }
        if input.position() != self.bytes.len() as u64 {
            return Err(sql_error::invalid_row());
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_payloads_keep_contents_and_runtime_types() -> Result<()> {
        use std::sync::Arc;

        let binary: Arc<[u8]> = (0..=255).cycle().take(8192).collect();
        let row = vec![
            ScalarValue::NULL,
            ScalarValue::binary(Arc::from([])),
            ScalarValue::binary(Arc::from([0xff, 0, 1])),
            ScalarValue::binary(binary.clone()),
            ScalarValue::binary("中文".repeat(50).into_bytes().into()),
            ScalarValue::polymorphic_array(binary.clone(), Oid::INT4_ARRAY),
            ScalarValue::stored_bytes(&Oid::BYTEA.sql_type(), binary.clone(), 5000, true).unwrap(),
        ];
        let packet = encode(&row)?;
        let values: Row = decode(&packet)?;
        assert!(values[0].is_null());
        for (input, output) in row.iter().zip(&values).skip(1) {
            assert_eq!(output.as_bytes().unwrap(), input.as_bytes().unwrap());
        }
        assert_eq!(values[5].array_type(), Some(Oid::INT4_ARRAY));
        assert_eq!(values[6].stored_size(), Some(5000));
        assert!(values[6].is_pglz());
        assert!(decode::<Row>(&packet[..packet.len() - 1]).is_err());
        Ok(())
    }

    #[test]
    fn batches_preserve_rows_and_stop_at_receiver_boundaries() -> Result<()> {
        let mut batch = Batch::default();
        let mut packets = Vec::new();
        let mut send = |rows: Batch| {
            packets.push(encode(&rows)?);
            Ok(true)
        };
        for _ in 0..513 {
            batch.push(&vec![ScalarValue::NULL], &mut send)?;
        }
        batch.flush(send)?;
        assert_eq!(packets.len(), 3);
        let mut seen = 0;
        for packet in packets {
            decode::<Batch>(&packet)?.receive(|row| {
                assert!(row.len() == 1 && row[0].is_null());
                seen += 1;
                Ok(true)
            })?;
        }
        assert_eq!(seen, 513);
        let mut sent = 0;
        let mut send = |rows: Batch| {
            sent += 1;
            assert!(rows.count == 1 || rows.bytes.len() <= Batch::BYTES);
            Ok(true)
        };
        batch.push(&vec![], &mut send)?;
        batch.push(&vec![ScalarValue::NULL; Batch::BYTES], &mut send)?;
        assert_eq!(sent, 2);
        assert!(
            Batch {
                count: 1,
                bytes: vec![]
            }
            .receive(|_| Ok(true))
            .is_err()
        );
        Ok(())
    }
}
