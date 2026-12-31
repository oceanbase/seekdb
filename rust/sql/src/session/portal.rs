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

use crate::SelectColumn;
use executor::{ExecContext, MemoryLimit};
use super::OutputRow;
use column_batch::DataChunk;
use std::num::NonZeroUsize;
use sql_error::{Diagnostic, SqlState};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use values::ScalarValue;

type Row = Vec<ScalarValue>;

#[derive(Default)]
pub(in crate::session) struct Portals {
    entries: RefCell<BTreeMap<String, Entry>>,
    serial: Cell<u64>,
    unnamed: Cell<u64>,
    used: Cell<usize>,
}

struct Entry {
    id: u64,
    info: super::cursor::Info,
    pinned: bool,
    data: Option<Rows>,
}

pub(super) struct Rows {
    locator: Option<catalog::RelationVersion>,
    columns: Vec<SelectColumn>,
    query: Option<Box<query::Query>>,
    cache: super::batches::Batches,
    scroll: bool,
    position: i64,
    complete: bool,
    failed: bool,
    bytes: usize,
}

pub(super) use parser::CursorMotion as Motion;
mod command;
mod query;
pub(super) use query::QueryPlan;

fn missing(name: &str) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_CURSOR,
        format!(r#"cursor "{name}" does not exist"#),
    )
    .into()
}

fn busy(name: &str) -> error::Error {
    Diagnostic::error(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!(r#"portal "{name}" cannot be run"#),
    )
    .into()
}

impl Portals {
    pub(super) fn append_rows(&self, rows: &mut Vec<Row>) {
        rows.extend(self.entries.borrow().iter().map(|(name, entry)| {
            entry.info.row(name, entry.data.as_ref().is_some_and(|data| data.scroll), false, false)
        }));
    }

    pub(super) fn contains(&self, name: &str) -> bool { self.entries.borrow().contains_key(name) }

    pub(in crate::session) fn positioned_row(
        &self, name: &str, table: &catalog::Relation,
    ) -> error::Result<ScalarValue> {
        let entries = self.entries.borrow();
        let entry = entries.get(name).ok_or_else(|| missing(name))?;
        let rows = entry.data.as_ref().ok_or_else(|| busy(name))?;
        if rows.locator != Some(table.version()) {
            return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cursor "{name}" is not a simply updatable scan of table "{}""#, table.name)).into());
        }
        if rows.failed { return Err(busy(name)); }
        let row = rows.current()?.filter(|row| row.len() > rows.columns.len()).ok_or_else(|| {
            Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cursor "{name}" is not positioned on a row"#))
        })?;
        row.value(rows.columns.len())
    }

    pub(super) fn available(&self, name: &str) -> error::Result<()> {
        if self.entries.borrow().contains_key(name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_CURSOR,
                format!(r#"cursor "{name}" already in use"#),
            )
            .into());
        }
        Ok(())
    }

    pub(super) fn generate(&self) -> String {
        loop {
            let id = self.unnamed.get().wrapping_add(1);
            self.unnamed.set(id);
            let name = format!("<unnamed portal {id}>");
            if !self.entries.borrow().contains_key(&name) {
                return name;
            }
        }
    }

    fn open(
        &self,
        name: &str,
        source: &[u8],
        columns: &[SelectColumn],
        cache: super::batches::Batches,
        locator: Option<catalog::RelationVersion>,
        scroll: bool,
        pinned: bool,
        control: ExecContext<'_>,
    ) -> error::Result<u64> {
        self.available(name)?;
        let bytes = columns.iter().fold(
            size_of::<Entry>() + size_of::<String>() + name.len() + source.len(),
            |n, c| {
                n.saturating_add(
                    size_of::<SelectColumn>()
                        + c.name.len()
                        + c.original_name.len()
                        + c.table.len()
                        + c.original_table.len()
                        + c.schema.len(),
                )
            },
        );
        let info = super::cursor::Info::new(source)?;
        let id = self.serial.get().checked_add(1).ok_or(MemoryLimit)?;
        self.charge(bytes, control)?;
        let data = Rows {
            locator,
            columns: columns[..columns.len() - usize::from(locator.is_some())].to_vec(),
            query: None,
            cache,
            scroll,
            position: 0,
            complete: false,
            failed: false,
            bytes,
        };
        self.entries.borrow_mut().insert(
            name.into(),
            Entry {
                id,
                info,
                pinned,
                data: Some(data),
            },
        );
        self.serial.set(id);
        Ok(id)
    }

    fn charge(&self, bytes: usize, control: ExecContext<'_>) -> error::Result<()> {
        let total = self
            .used
            .get()
            .checked_add(bytes)
            .filter(|n| *n <= control.memory_budget_bytes())
            .ok_or(MemoryLimit)?;
        self.used.set(total);
        Ok(())
    }

    pub(super) fn id(&self, name: &str) -> error::Result<u64> {
        self.entries
            .borrow()
            .get(name)
            .map(|entry| entry.id)
            .ok_or_else(|| missing(name))
    }

    pub(super) fn with_rows<T>(
        &self,
        name: &str,
        id: u64,
        run: impl FnOnce(&mut Rows) -> error::Result<T>,
    ) -> error::Result<T> {
        let mut rows = self
            .entries
            .borrow_mut()
            .get_mut(name)
            .filter(|entry| entry.id == id)
            .ok_or_else(|| missing(name))?
            .data
            .take_if(|rows| !rows.failed)
            .ok_or_else(|| busy(name))?;
        let result = run(&mut rows);
        if rows.failed {
            // Even a cached motion can fail before taking the query.
            // Keep the failed portal name, but release all its readers.
            rows.query = None;
            rows.cache.discard_before(rows.cache.len());
        } else {
            rows.suspend();
        }
        let mut entries = self.entries.borrow_mut();
        let entry = entries
            .get_mut(name)
            .filter(|entry| entry.id == id)
            .ok_or_else(|| missing(name))?;
        entry.data = Some(rows);
        result
    }

    pub(super) fn close(&self, name: &str, automatic: bool) -> error::Result<()> {
        let mut entries = self.entries.borrow_mut();
        let entry = entries.get(name).ok_or_else(|| missing(name))?;
        if entry.pinned && !automatic {
            return Err(Diagnostic::error(
                SqlState::INVALID_CURSOR_STATE,
                format!(r#"cannot drop pinned portal "{name}""#),
            )
            .into());
        }
        let rows = entry.data.as_ref().ok_or_else(|| Diagnostic::error(
            SqlState::INVALID_CURSOR_STATE, format!(r#"cannot drop active portal "{name}""#),
        ))?;
        self.used.set(self.used.get() - rows.bytes);
        entries.remove(name);
        Ok(())
    }

    pub(super) fn close_all(&self) {
        // with_rows takes the payload while a portal is executing. Its
        // caller owns that payload and must be able to return it afterwards.
        self.entries.borrow_mut().retain(|_, entry| {
            let Some(rows) = &entry.data else { return true };
            if entry.pinned { return true; }
            self.used.set(self.used.get() - rows.bytes);
            false
        });
    }

    pub(super) fn mark(&self) -> u64 {
        self.serial.get()
    }

    pub(super) fn rollback(&self, mark: u64) {
        self.entries.borrow_mut().retain(|_, entry| {
            if entry.id > mark {
                if let Some(rows) = &entry.data {
                    self.used.set(self.used.get() - rows.bytes);
                }
                return false;
            }
            true
        });
    }

    pub(in crate::session) fn clear(&mut self) {
        self.entries.get_mut().clear();
        self.used.set(0);
    }
}

fn row_bytes(row: &Row) -> usize {
    row.iter().fold(
        2 * size_of::<Row>() + row.capacity() * size_of::<ScalarValue>(),
        |n, v| n.saturating_add(v.retained_payload_bytes()),
    )
}

type Pull<'a> = dyn FnMut(NonZeroUsize, &mut DataChunk) -> error::Result<bool> + 'a;
type Receive<'a> = dyn FnMut(&[SelectColumn], OutputRow<'_>) -> error::Result<()> + 'a;

impl Rows {
    fn seen(&self) -> i64 {
        self.cache.len() as i64
    }

    fn fill(
        &mut self,
        control: ExecContext<'_>,
        target: Option<i64>,
        pull: &mut Pull<'_>,
    ) -> error::Result<()> {
        while !self.complete && target.is_none_or(|limit| self.seen() < limit) {
            control.check()?;
            let remaining = target.map_or(i64::MAX, |limit| limit - self.seen());
            let request = remaining.min(column_batch::MAX_ROWS as i64) as usize;
            let demand = NonZeroUsize::new(request).ok_or_else(sql_error::invalid_row)?;
            if !self.scroll {
                self.cache.discard_before(self.cache.len());
            }
            let mut chunk = DataChunk::default();
            if !pull(demand, &mut chunk)? {
                self.complete = true;
                break;
            }
            self.cache.append(chunk)?;
        }
        Ok(())
    }

    // One public command borrows the executor and validates its guest
    // bindings once. Advancing the position never reruns a cached row.
    fn operate(
        &mut self,
        control: ExecContext<'_>,
        motion: Motion,
        is_move: bool,
        receive: Option<&mut Receive<'_>>,
        pull: &mut Pull<'_>,
    ) -> error::Result<u64> {
        let Some(receive) = receive else {
            return self.advance(control, motion, is_move, pull);
        };
        let (step, count) = match motion {
            Motion::Traverse(n) if n != 0 => (Motion::Traverse(n.signum()), n.unsigned_abs()),
            _ => (motion, 1),
        };
        let mut fetched = 0;
        while fetched < count {
            control.check()?;
            let remaining = (count - fetched).min(column_batch::MAX_ROWS as u64) as usize;
            let moved = self.advance(control, step, false, &mut |request, output| {
                let request = if matches!(step, Motion::Traverse(1)) {
                    NonZeroUsize::new(remaining).unwrap()
                } else {
                    request
                };
                pull(request, output)
            })?;
            if moved == 0 { break; }
            let row = self.current()?.ok_or_else(sql_error::invalid_row)?;
            receive(&self.columns, row.prefix(self.columns.len())?)?;
            fetched += 1;
        }
        Ok(fetched)
    }

    fn advance(
        &mut self,
        control: ExecContext<'_>,
        motion: Motion,
        is_move: bool,
        pull: &mut Pull<'_>,
    ) -> error::Result<u64> {
        self.failed = true;
        let old = self.position;
        let on_row = old > 0 && old <= self.seen();
        let backwards = match motion {
            Motion::Traverse(n) | Motion::Relative(n) => n < 0 || (n == 0 && !is_move && on_row),
            Motion::Absolute(n) => n < 0 || (n <= old && old > 0),
        };
        if backwards && !self.scroll {
            let mut error = Diagnostic::error(
                SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "cursor can only scan forward",
            );
            error.hint = Some("Declare it with SCROLL option to enable backward scan.".into());
            return Err(error.into());
        }
        let target = match motion {
            Motion::Traverse(n) | Motion::Relative(n) => old.saturating_add(n),
            Motion::Absolute(n) if n < 0 => {
                self.fill(control, None, pull)?;
                self.seen() + 1 + n
            }
            Motion::Absolute(n) => n,
        };
        self.fill(control, Some(target), pull)?;
        self.position = target.clamp(0, self.seen() + 1);
        if !self.scroll {
            self.cache.discard_before((self.position - 1).max(0) as usize);
        }
        let moved = match motion {
            Motion::Traverse(n) if n > 0 => self.position.min(self.seen()) - old.min(self.seen()),
            Motion::Traverse(n) if n < 0 => old.max(1) - self.position.max(1),
            _ => i64::from(self.position > 0 && self.position <= self.seen()),
        };
        self.failed = false;
        Ok(moved as u64)
    }

    fn current(&self) -> error::Result<Option<OutputRow<'_>>> {
        if self.position <= 0 || self.position > self.seen() {
            return Ok(None);
        }
        self.cache.at((self.position - 1) as usize).map(Some)
    }

    pub(super) fn row(&self) -> error::Result<(&[SelectColumn], Option<Row>)> {
        let row = self.current()?.map(|row| row.prefix(self.columns.len())?.retain()).transpose()?;
        Ok((&self.columns, row))
    }
}
