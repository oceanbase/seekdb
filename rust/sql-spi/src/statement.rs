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
pub type SlotRef = (usize, Option<usize>);

/// Name resolution is synchronous. Only referenced values are copied.
pub trait Parameters {
    fn conflict(&self) -> sql_types::query::NameConflict<'_>;
    fn lookup(&self, label: Option<&str>, name: &str, field: Option<&str>) -> Option<SlotRef>;
    fn value(&self, slot: SlotRef) -> Result<(SqlType, ScalarValue)>;
    fn name(&self, slot: SlotRef) -> Result<(usize, String)>;
    fn current_of(&self, name: &str) -> Result<Option<String>>;
}

pub enum Bind<'a> {
    Named(&'a dyn Parameters),
    Positional(&'a [(SqlType, ScalarValue)]),
}

#[derive(Default)]
pub struct Arguments {
    pub names: Vec<(usize, String)>,
    pub types: Vec<Option<SqlType>>,
    pub values: Row,
}

#[derive(Clone, Copy)]
pub enum Demand {
    First,
    CheckMany,
    All,
    Discard,
}

#[derive(Clone, Copy)]
pub enum Purpose {
    Query,
    Expression,
    Cursor { positioned: bool },
    ReturnQuery,
}

pub struct Output {
    pub processed: u64,
    pub first: Option<Row>,
}

/// A reentrant consumer may execute SQL for each row. Publish pending
/// checks before yielding to it and bound how far execution runs ahead.
#[derive(Clone, Copy)]
pub enum StreamMode {
    Reentrant,
    Collect,
}

pub trait Plan {
    fn columns(&self) -> &[Column];
    fn arguments(&self) -> &Arguments;
    fn constant(&self) -> bool;
    fn read(&self, demand: Demand) -> Result<Output>;
    /// Return false to stop pulling. A loop can execute nested SQL per row.
    fn stream(&self, mode: StreamMode, receive: &mut dyn FnMut(Row) -> Result<bool>) -> Result<()>;
    fn open(self: Box<Self>, name: &str, scroll: Option<bool>, pinned: bool) -> Result<u64>;
}

pub struct Returning {
    pub columns: Vec<Column>,
    pub row: Option<Row>,
    pub arguments: Arguments,
    pub processed: u64,
}

pub trait Statements {
    fn sql_mode(&self) -> parser::SqlMode;
    fn prepare(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        purpose: Purpose,
        names: bool,
    ) -> Result<Option<Box<dyn Plan + '_>>>;
    fn command(&self, source: &[u8], bind: Bind<'_>) -> Result<u64>;
    fn returning(&self, source: &[u8], bind: Bind<'_>, names: bool) -> Result<Returning>;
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
