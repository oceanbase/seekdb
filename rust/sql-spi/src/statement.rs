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
use std::sync::Arc;
use values::ScalarValue;

pub type Row = Vec<ScalarValue>;
pub type Column = (String, SqlType);

/// An expression with a fixed binding in one compiled program. Occurrences
/// with identical SQL and the same lexical scope can share a site. Create
/// a fresh site for every distinct binding and every compilation.
#[derive(Clone)]
pub struct ExpressionSite(Arc<[u8]>);

impl ExpressionSite {
    pub fn new(sql: &[u8]) -> Self { Self(sql.into()) }

    pub fn same_site(&self, other: &Self) -> bool { Arc::ptr_eq(&self.0, &other.0) }
}

impl std::ops::Deref for ExpressionSite {
    type Target = [u8];

    fn deref(&self) -> &[u8] { &self.0 }
}

/// IDs belong to one binding unless the provider opts into stable slots.
pub trait Parameters {
    /// Borrow this call's value for a slot with a fixed ID and declared
    /// type at this expression site. Dynamic references return None.
    /// A SQL NULL is still a value.
    fn scalar(&self, _id: usize) -> Option<&ScalarValue> { None }

    fn conflict(&self) -> sql_types::query::NameConflict<'static>;
    fn record_fields(&self, name: &str) -> Option<Vec<String>>;
    fn resolve(&mut self, path: &[&str]) -> Option<usize>;
    fn value(&self, id: usize, store: bool) -> Result<(SqlType, ScalarValue)>;
    fn name(&self, id: usize) -> Result<(usize, String)>;
    fn current_of(&self, name: &str) -> Result<Option<String>>;
}

pub enum Bind<'a> {
    Named(&'a mut dyn Parameters),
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
    /// Explicit OPEN needs a positioned portal. A FOR query streams rows
    /// directly and can consume a dynamic command with RETURNING.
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
    fn parameterized(&self) -> bool;
    fn constant(&self) -> bool;
    /// For a reusable scalar, list the original binding IDs in SQL slot order.
    /// Positional IDs start at zero. A plan never retains the caller's frame.
    fn expression_parameters(&self) -> Option<&[usize]> { None }
    /// Read by original binding ID. Fetch only slots reached during execution.
    /// None means the binding expired. A SQL NULL remains Some(ScalarValue::NULL).
    fn try_evaluate_with<'a>(
        &self,
        _fetch: &'a dyn Fn(usize) -> Option<&'a ScalarValue>,
    ) -> Result<Option<ScalarValue>> {
        Ok(None)
    }
    /// Read the initial row of a reusable scalar, including a SQL NULL.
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
pub enum CommandKind {
    Query,
    Write,
    Utility,
}

pub struct Executed {
    pub kind: CommandKind,
    pub columns: Vec<Column>,
    pub row: Option<Row>,
    pub arguments: Arguments,
    pub processed: u64,
}

/// Expected use of a binding in this invocation. Each use evaluates the
/// expression anew. The host may always return an ordinary plan.
#[derive(Clone, Copy)]
pub enum ExpressionUse {
    Once,
    Repeated,
}

pub enum Expression<'a> {
    Plan(Box<dyn Plan + 'a>),
    /// The single read has already happened. Carry its error separately
    /// from preparation errors so the language can add its read context.
    Scalar {
        ty: sql_types::Oid,
        parameterized: bool,
        constant: bool,
        result: Result<ScalarValue>,
    },
}

pub trait Statements {
    /// Simple names, including unresolved ones, must keep the same binding
    /// at this site. Other expressions use ordinary SQL preparation.
    fn start_expression(
        &self, site: &ExpressionSite, bind: Bind<'_>, _usage: ExpressionUse,
    ) -> Result<Expression<'_>> {
        self.prepare(site, bind, Purpose::Expression).map(Expression::Plan)
    }

    fn prepare(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        purpose: Purpose,
    ) -> Result<Box<dyn Plan + '_>>;
    /// The session classifies and binds SQL once. Read demand never limits
    /// the number of rows modified by a write. A repeatable static statement
    /// can supply an ID unique to its position within this invocation.
    fn execute(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        demand: Demand,
        names: bool,
        site: Option<usize>,
    ) -> Result<Executed>;
}

pub trait Cursors {
    fn layouts(&self, _name: &str) -> crate::RecordLayouts {
        crate::RecordLayouts::default()
    }
    fn available(&self, name: &str) -> Result<()>;
    fn generate(&self) -> String;
    fn id(&self, name: &str) -> Result<u64>;
    fn fetch(
        &self,
        name: &str,
        id: u64,
        motion: sql_types::query::CursorMotion,
        retain_layout: bool,
        receive: Option<&mut dyn FnMut(&[Column], Option<Row>, u64) -> Result<()>>,
    ) -> Result<u64>;
    fn close(&self, name: &str, automatic: bool) -> Result<()>;
}
