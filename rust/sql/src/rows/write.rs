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

use super::scan::scan;
use catalog::Relation;
use executor::{ScanBounds, StatementWriter};
use sql_types::RowLayout;
use values::{Row, ScalarValue};

pub(crate) struct Writer<'a> {
    pub rows: row_store::RowWriter<engine::StatementWrites<'a>>,
    pub access: &'a super::Access<'a>,
}

impl StatementWriter for Writer<'_> {
    type Storage = Relation;
    type Row<'row> = Row;
    type Error = error::Error;
    fn layout(storage: &Relation) -> &RowLayout {
        storage.codec().layout()
    }
    fn primary_slot(storage: &Relation) -> usize {
        storage.codec().primary_slot()
    }

    fn column_id(storage: &Relation, slot: usize) -> u64 {
        storage.codec().columns()[slot].id
    }

    fn visit(
        &mut self,
        storage: &Relation,
        selection: ScanBounds,
        mut consume: impl FnMut(Self::Row<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        let read = self
            .access
            .instance
            .engine()
            .read(storage.leaf().base.tablet, &self.access.snapshot, None)?;
        let mut rows = scan(storage, &read, selection)?;
        while let Some(row) = rows.advance()? {
            consume(row)?;
        }
        Ok(())
    }

    fn insert(&mut self, storage: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        self.rows
            .insert(storage.leaf(), row)
            .map_err(|error| crate::diagnostic::write_failure(error, storage, row))
    }

    fn delete(&mut self, storage: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        self.rows
            .delete(storage.leaf(), row)
            .map_err(|e| crate::diagnostic::write_failure(e, storage, row))
    }

    fn update(
        &mut self,
        storage: &Relation,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
    ) -> error::Result<()> {
        self.rows
            .update(storage.leaf(), before, after, assigned)
            .map_err(|error| crate::diagnostic::write_failure(error, storage, after))
    }
}
