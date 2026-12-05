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

use crate::bridge::{error_code, ffi};
use crate::{checked, with_transaction, Error, Result};

pub use ffi::CatalogTable;

/// A projected row borrows its field data for one synchronous visit.
pub struct ProjectedRow<'row>(&'row [ffi::ReadCell<'row>]);

impl ProjectedRow<'_> {
    pub fn integer(&self, index: usize) -> Result<Option<i64>> {
        let cell = self.0.get(index).ok_or(Error::InvalidArgument)?;
        match cell.kind {
            ffi::CellKind::Null => Ok(None),
            ffi::CellKind::Integer => Ok(Some(cell.integer)),
            _ => Err(Error::InvalidData),
        }
    }

    pub fn bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        let cell = self.0.get(index).ok_or(Error::InvalidArgument)?;
        match cell.kind {
            ffi::CellKind::Null => Ok(None),
            ffi::CellKind::Bytes => Ok(Some(cell.bytes)),
            _ => Err(Error::InvalidData),
        }
    }
}

pub(crate) struct RowVisitor<'a> {
    consume: &'a mut dyn FnMut(ProjectedRow<'_>) -> Result<()>,
    error: Option<Error>,
}

impl RowVisitor<'_> {
    pub(crate) fn accept(&mut self, cells: &[ffi::ReadCell<'_>]) -> i32 {
        self.error = (self.consume)(ProjectedRow(cells)).err();
        self.error.map_or(0, error_code)
    }
}

/// A read capability scoped to one engine statement and its snapshot.
pub struct ReadStatement<'a>(&'a ffi::EngineStatement);

impl<'a> ReadStatement<'a> {
    pub(crate) fn new(engine: &'a ffi::EngineStatement) -> Self {
        Self(engine)
    }

    /// Look up a single varchar primary key under its catalog collation.
    pub fn get<T>(
        &self,
        table: CatalogTable,
        key: &[u8],
        fields: &[&str],
        decode: impl FnOnce(ProjectedRow<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut decode = Some(decode);
        let mut result = None;
        self.visit(table, Some(key), fields, |row| {
            let decode_row = decode.take().ok_or(Error::Unexpected)?;
            result = Some(decode_row(row)?);
            Ok(())
        })?;
        Ok(result)
    }

    pub fn scan(
        &self,
        table: CatalogTable,
        fields: &[&str],
        consume: impl FnMut(ProjectedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        self.visit(table, None, fields, consume)
    }

    fn visit(
        &self,
        table: CatalogTable,
        key: Option<&[u8]>,
        fields: &[&str],
        mut consume: impl FnMut(ProjectedRow<'_>) -> Result<()>,
    ) -> Result<()> {
        if fields.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let fields = fields
            .iter()
            .map(|name| ffi::ColumnName { name })
            .collect::<Vec<_>>();
        let mut visitor = RowVisitor {
            consume: &mut consume,
            error: None,
        };
        let code = self.0.visit_rows(
            table,
            &fields,
            key.is_some(),
            key.unwrap_or_default(),
            &mut visitor,
        );
        visitor.error.map_or_else(|| checked(code), Err)
    }
}

pub fn read_transaction<T>(work: impl FnOnce(&ReadStatement<'_>) -> Result<T>) -> Result<T> {
    with_transaction(true, |engine| {
        work(&ReadStatement::new(engine.as_ref().get_ref()))
    })
}
