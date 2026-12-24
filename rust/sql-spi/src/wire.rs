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

#[derive(Serialize, Deserialize)]
pub struct Routine {
    pub name: String,
    pub source: Vec<u8>,
    pub names: Vec<String>,
    pub args: Vec<SqlType>,
    pub result: SqlType,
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
            result: d.result.clone(),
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
            result: &self.result,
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
#[derive(Serialize, Deserialize, Clone, Copy)]
pub enum Conflict {
    Error,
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
    Row(Row),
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
    Emit(Row),
    AssignElement(ScalarValue, Oid, Row, ScalarValue),
    Assign(Oid, Oid, ScalarValue),
    CheckDomain(Oid, ScalarValue),
    Prepare(Vec<u8>, Binding, Purpose),
    Execute(Vec<u8>, Binding, Demand, bool),
    Read(u32, Demand),
    Stream(u32, StreamMode),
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
}
