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

use error::Result;
use sql_types::SqlType;
use values::ScalarValue;

pub type Row = Vec<ScalarValue>;
pub type Column = (String, SqlType);

/// Ids belong to one binding operation. SQL only knows the spelling of a
/// reference and the conflict decision supplied by its owner.
pub trait Parameters {
    /// Can this expression supply the whole scalar call when the result
    /// already has the declared type? Every referenced ID must denote the
    /// same zero-based argument on every call. Opt in only if a later call
    /// needs no other actions, scope changes, or language-level checks.
    fn projects_arguments(&self) -> bool { false }

    fn conflict(&self) -> sql_types::query::NameConflict<'_>;
    fn record_fields(&self, name: &str) -> Option<Vec<String>>;
    fn resolve(&mut self, path: &[&str]) -> Option<usize>;
    fn value(&self, id: usize) -> Result<(SqlType, ScalarValue)>;
    fn name(&self, id: usize) -> Result<(usize, String)>;
    fn current_of(&self, name: &str) -> Result<Option<String>>;
}

pub enum Bind<'a> {
    Named(&'a mut dyn Parameters),
    Positional(&'a [(SqlType, ScalarValue)]),
}

#[derive(Default)]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Arguments {
    pub names: Vec<(usize, String)>,
    pub types: Vec<Option<SqlType>>,
    pub values: Row,
}

#[derive(Clone, Copy)]
#[derive(serde::Serialize, serde::Deserialize)]
pub enum Demand {
    First,
    CheckMany,
    All,
    Discard,
}

#[derive(Clone, Copy)]
#[derive(serde::Serialize, serde::Deserialize)]
pub enum Purpose {
    Query,
    Expression,
    /// Explicit OPEN needs a positioned portal. A FOR query streams rows
    /// directly and can consume a dynamic command with RETURNING.
    Cursor { positioned: bool },
    /// A query whose output must be a row stream.
    ResultSet,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Output {
    pub processed: u64,
    pub first: Option<Row>,
}

/// A reentrant consumer may execute SQL for each row. Publish pending
/// checks before yielding to it and bound how far execution runs ahead.
#[derive(Clone, Copy)]
#[derive(serde::Serialize, serde::Deserialize)]
pub enum StreamMode {
    Reentrant,
    Collect,
}

pub trait Plan {
    /// Only a proxy can identify a remote plan. The token belongs to this call.
    fn remote_handle(&self) -> Option<u32> { None }
    fn columns(&self) -> &[Column];
    fn parameterized(&self) -> bool;
    fn constant(&self) -> bool;
    /// For a reusable scalar, list the original binding IDs in SQL slot order.
    /// Positional IDs start at zero. A plan never retains the caller's frame.
    fn expression_parameters(&self) -> Option<&[usize]>;
    /// Evaluate this scalar with fresh values matching the original slot types.
    /// Only valid when expression_parameters returned Some. None means
    /// binding expired before execution. A SQL NULL is Some(ScalarValue::NULL).
    fn try_evaluate(&self, values: &[ScalarValue]) -> Result<Option<ScalarValue>>;
    /// Fetch by original binding ID, not by position in the SQL argument row.
    /// The plan owns the mapping. A local plan can request just the values
    /// reached by this evaluation. A proxy gathers one row for its transport.
    fn try_evaluate_with<'a>(
        &self,
        fetch: &'a dyn Fn(usize) -> Option<&'a ScalarValue>,
    ) -> Result<Option<ScalarValue>> {
        let ids = self.expression_parameters().ok_or_else(sql_error::invalid_row)?;
        let values = ids.iter()
            .map(|&id| fetch(id).cloned().ok_or_else(sql_error::unsupported))
            .collect::<Result<Row>>()?;
        self.try_evaluate(&values)
    }
    /// Read the first evaluation with the original parameters. Only valid
    /// for a reusable expression (expression_parameters returned Some).
    /// A proxy can use the ordinary row protocol. The SQL planner guarantees
    /// exactly one row and one column, including for a SQL NULL.
    fn read_scalar(&self) -> Result<ScalarValue> {
        let Output { processed: 1, first: Some(row) } = self.read(Demand::CheckMany)? else {
            return Err(sql_error::invalid_row());
        };
        let [value] = <[_; 1]>::try_from(row).map_err(|_| sql_error::invalid_row())?;
        Ok(value)
    }
    fn read(&self, demand: Demand) -> Result<Output>;
    /// Return false to stop pulling. A loop can execute nested SQL per row.
    fn stream(&self, mode: StreamMode, receive: &mut dyn FnMut(Row) -> Result<bool>) -> Result<()>;
    fn open(self: Box<Self>, name: &str, source: &[u8], scroll: Option<bool>, pinned: bool) -> Result<u64>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[derive(serde::Serialize, serde::Deserialize)]
pub enum CommandKind {
    Query,
    Write,
    Utility,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Executed {
    pub kind: CommandKind,
    pub columns: Vec<Column>,
    pub row: Option<Row>,
    pub arguments: Arguments,
    pub processed: u64,
}

pub trait Statements {
    fn prepare(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        purpose: Purpose,
    ) -> Result<Box<dyn Plan + '_>>;
    /// The session classifies and binds SQL once. Read demand never limits
    /// the number of rows modified by a write.
    fn execute(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        demand: Demand,
        names: bool,
    ) -> Result<Executed>;
}

pub trait Cursors {
    fn available(&self, name: &str) -> Result<()>;
    fn generate(&self) -> String;
    fn id(&self, name: &str) -> Result<u64>;
    fn fetch(
        &self,
        name: &str,
        id: u64,
        motion: sql_types::query::CursorMotion,
        receive: Option<&mut dyn FnMut(&[Column], Option<Row>, u64) -> Result<()>>,
    ) -> Result<u64>;
    fn close(&self, name: &str, automatic: bool) -> Result<()>;
}
