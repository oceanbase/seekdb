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
use sql_error::{Diagnostic, SqlState};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use values::ScalarValue;

type Row = Vec<ScalarValue>;

#[derive(Default)]
pub(in crate::session) struct Portals {
    entries: RefCell<BTreeMap<String, Entry>>,
    serial: Cell<u64>,
    unnamed: Cell<u64>,
    used: Cell<usize>,
    savepoints: Vec<(Vec<u8>, u64)>,
}

struct Entry {
    id: u64,
    info: super::cursor::Info,
    pinned: bool,
    opening: bool,
    data: Option<Rows>,
}

pub(super) struct Rows {
    locator: Option<catalog::RelationVersion>,
    columns: Vec<SelectColumn>,
    query: Option<Box<query::Query>>,
    cache: VecDeque<Row>,
    scroll: bool,
    seen: i64,
    position: i64,
    complete: bool,
    failed: bool,
    bytes: usize,
}

pub(super) use parser::CursorMotion as Motion;
mod command;
mod query;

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
        rows.current().and_then(|row| row.get(rows.columns.len())).cloned().ok_or_else(|| {
            Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cursor "{name}" is not positioned on a row"#)).into()
        })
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
            cache: VecDeque::new(),
            scroll,
            seen: 0,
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
                opening: true,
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
        let mut entries = self.entries.borrow_mut();
        let entry = entries
            .get_mut(name)
            .filter(|entry| entry.id == id)
            .ok_or_else(|| missing(name))?;
        entry.opening = false;
        entry.data = Some(rows);
        result
    }

    pub(super) fn close(&self, name: &str, automatic: bool) -> error::Result<()> {
        let mut entries = self.entries.borrow_mut();
        let entry = entries.get(name).ok_or_else(|| missing(name))?;
        if entry.opening && !automatic {
            return Err(Diagnostic::error(
                SqlState::INVALID_CURSOR_STATE,
                format!(r#"cannot drop portal "{name}" while it is being set up"#),
            ).into());
        }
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
        self.savepoints.clear();
    }

    pub(in crate::session) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push((name.into(), self.mark()));
    }

    pub(in crate::session) fn restore(&mut self, name: &[u8], rollback: bool) {
        if let Some(index) = self.savepoints.iter().rposition(|(saved, _)| saved == name) {
            if rollback {
                self.rollback(self.savepoints[index].1);
            }
            self.savepoints.truncate(index + usize::from(rollback));
        }
    }
}

fn row_bytes(row: &Row) -> usize {
    row.iter().fold(
        2 * size_of::<Row>() + row.capacity() * size_of::<ScalarValue>(),
        |n, v| n.saturating_add(v.retained_payload_bytes()),
    )
}

impl Rows {
    fn skip_prefix(&mut self, through: i64, portals: &Portals) {
        while !self.cache.is_empty() && self.seen - (self.cache.len() as i64) < through {
            let bytes = row_bytes(&self.cache.pop_front().unwrap());
            portals.used.set(portals.used.get() - bytes);
            self.bytes -= bytes;
        }
        if self.cache.capacity() > 4 && self.cache.len() < self.cache.capacity() / 4 {
            self.cache.shrink_to_fit();
        }
    }

    fn fill(
        &mut self,
        portals: &Portals,
        control: ExecContext<'_>,
        target: Option<i64>,
        mut pull: impl FnMut() -> error::Result<Option<Row>>,
    ) -> error::Result<()> {
        while !self.complete && target.is_none_or(|limit| self.seen < limit) {
            control.check()?;
            let Some(row) = pull()? else {
                self.complete = true;
                break;
            };
            if !self.scroll && target.is_some() {
                self.skip_prefix(self.seen, portals);
            }
            let bytes = row_bytes(&row);
            portals.charge(bytes, control)?;
            self.bytes += bytes;
            self.cache.push_back(row);
            self.seen += 1;
        }
        Ok(())
    }

    fn advance(
        &mut self,
        portals: &Portals,
        control: ExecContext<'_>,
        motion: Motion,
        is_move: bool,
        mut pull: impl FnMut() -> error::Result<Option<Row>>,
    ) -> error::Result<u64> {
        self.failed = true;
        let old = self.position;
        let on_row = old > 0 && old <= self.seen;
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
                self.fill(portals, control, None, &mut pull)?;
                self.seen + 1 + n
            }
            Motion::Absolute(n) => n,
        };
        self.fill(portals, control, Some(target), pull)?;
        self.position = target.clamp(0, self.seen + 1);
        if !self.scroll {
            self.skip_prefix(self.position - 1, portals);
        }
        let moved = match motion {
            Motion::Traverse(n) if n > 0 => self.position.min(self.seen) - old.min(self.seen),
            Motion::Traverse(n) if n < 0 => old.max(1) - self.position.max(1),
            _ => i64::from(self.position > 0 && self.position <= self.seen),
        };
        self.failed = false;
        Ok(moved as u64)
    }

    fn current(&self) -> Option<&Row> {
        let offset = self.position - (self.seen - self.cache.len() as i64) - 1;
        self.cache.get(offset as usize)
    }

    pub(super) fn row(&self) -> (&[SelectColumn], Option<Row>) {
        (&self.columns, self.current().map(|row| row[..self.columns.len()].to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_only_portals_release_consumed_rows_and_closed_portals_return_their_budget() {
        let portals = Portals::default();
        let control = ExecContext::default().with_memory_budget_bytes(4096);
        let row = || Ok(Some(vec![ScalarValue::binary(vec![42; 2300].into())]));
        let advance = |name, id, count| {
            portals.with_rows(name, id, |data| {
                data.advance(&portals, control, Motion::Traverse(count), true, row)
            })
        };
        let first = portals.open("first", b"SELECT 1", &[], None, false, false, control).unwrap();
        let second = portals.open("second", b"SELECT 1", &[], None, true, false, control).unwrap();
        assert_eq!(advance("first", first, 100).unwrap(), 100);
        let error = advance("second", second, 1).unwrap_err();
        assert_eq!(
            crate::into_diagnostic(error).unwrap().state,
            SqlState::OUT_OF_MEMORY
        );
        portals.close("first", false).unwrap();
        portals.close("second", false).unwrap();
        let third = portals.open("third", b"SELECT 1", &[], None, true, false, control).unwrap();
        assert_eq!(advance("third", third, 1).unwrap(), 1);
        let error = advance("third", third, 1).unwrap_err();
        assert_eq!(
            crate::into_diagnostic(error).unwrap().state,
            SqlState::OUT_OF_MEMORY
        );
    }
}
