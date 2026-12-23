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

//! Transaction-local cursors retain row identity separately from the FETCH projection.
use super::{ObjectNames, Reply, Session};
use parser::Node;
use sql_error::{Diagnostic, SqlState};
use values::ScalarValue;

struct HeapScan {
    relation: catalog::Oid,
    origin: HeapOrigin,
    query: Node,
}

// A local heap key is unique only within its source tablet. Family scans
// project the source OID immediately before that key.
enum HeapOrigin {
    Single(engine::TabletId),
    Family(std::collections::BTreeMap<u32, engine::TabletId>),
}

impl HeapOrigin {
    fn source(row: &[ScalarValue]) -> Option<u32> {
        u32::try_from(row.get(row.len().checked_sub(2)?)?.as_i64().ok()??).ok()
    }

    fn tablet(&self, row: &[ScalarValue]) -> Option<engine::TabletId> {
        match self {
            Self::Single(tablet) => Some(*tablet),
            Self::Family(leaves) => leaves.get(&Self::source(row)?).copied(),
        }
    }
}

struct Position {
    relation: catalog::Oid,
    column: String,
    slot: usize,
}

// Keep the plan, its binding slots and its MVCC view together. DECLARE
// resolves names and takes relation locks without evaluating projections.
struct PendingRead {
    plan: super::ReadPlan,
    arguments: Vec<ScalarValue>,
    bindings: Vec<crate::rows::Binding>,
    snapshot: engine::Snapshot,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retention {
    Transaction,
    OnCommit,
    Held,
}

pub(super) struct Cursor {
    retention: Retention,
    relations: Vec<catalog::Oid>,
    pending: Option<Box<PendingRead>>,
    columns: Vec<crate::SelectColumn>,
    rows: Vec<Vec<ScalarValue>>,
    // Zero is before the first row, len + 1 is after the last row.
    at: usize,
    scroll: bool,
    binary: bool,
    position: Option<Position>,
    // Keep repeated OIDs: each locked alias is a separate row reference.
    lock_targets: Option<Vec<catalog::Oid>>,
    lock_scan: Option<LockScan>,
    command_mark: usize,
    command_source: Option<(HeapOrigin, Vec<usize>)>,
    current: Option<i64>,
}

struct LockScan {
    start: engine::WritePosition,
    skipped: usize,
}

impl Cursor {
    fn resolve_commands(
        rows: &mut [Vec<ScalarValue>], origin: &HeapOrigin, slots: &[usize],
        commands: &crate::rows::commands::HeapCommands,
    ) -> error::Result<()> {
        for row in rows {
            let tablet = origin.tablet(row).ok_or_else(sql_error::invalid_row)?;
            let id = row.pop().and_then(|v| v.as_i64().ok().flatten()).ok_or_else(sql_error::invalid_row)?;
            if matches!(origin, HeapOrigin::Family(_)) { row.pop(); }
            let word = commands.raw(tablet, id);
            for &slot in slots { row[slot] = ScalarValue::bigint(word.into()); }
        }
        Ok(())
    }

    fn pinned_page(&self, commands: &crate::rows::commands::HeapCommands) -> Option<(engine::TabletId, u64)> {
        let (tablet, _) = self.command_source.as_ref()?;
        let row = self.rows.get(self.at.checked_sub(1)?)?;
        let id = u64::try_from(row.last()?.as_i64().ok()??).ok()?;
        let tablet = tablet.tablet(row)?;
        Some((tablet, commands.page_at(tablet, id, self.command_mark)?))
    }

    // A forward locking cursor must ignore versions this transaction has
    // since replaced or deleted. Only visit rows demanded by this motion:
    // an unread row may become visible again after ROLLBACK TO.
    fn recheck_locked(&mut self, motion: parser::CursorMotion, snapshot: &engine::Snapshot) -> error::Result<()> {
        use parser::CursorMotion::*;
        let (Some(scan), Some((tablet, _))) = (&mut self.lock_scan, &self.command_source) else { return Ok(()) };
        let end = match motion {
            Traverse(n) | Relative(n) if n > 0 => self.at.saturating_add(n as usize),
            Absolute(n) if n > 0 => n as usize,
            _ => return Ok(()),
        };
        let mut next = self.at;
        while next < end {
            let index = next + scan.skipped;
            let Some(row) = self.rows.get(index) else {
                self.rows.truncate(next);
                self.lock_scan = None;
                break;
            };
            let id = row.last().ok_or_else(sql_error::invalid_row)?.as_i64().map_err(scalar::Error::from)?
                .ok_or_else(sql_error::invalid_row)?;
            let source = tablet.tablet(row).ok_or_else(sql_error::invalid_row)?;
            if snapshot.changed_since(source, &row_store::key(id), scan.start)? {
                scan.skipped += 1;
            } else {
                if index != next { self.rows.swap(index, next); }
                next += 1;
            }
        }
        Ok(())
    }

    fn move_to(&mut self, motion: parser::CursorMotion, move_only: bool) -> error::Result<std::ops::Range<usize>> {
        use parser::CursorMotion::*;
        let target = match motion {
            // MOVE 0 only tests the position. FETCH 0 must revisit the
            // current tuple, which a forward-only scan cannot do.
            Traverse(0) | Relative(0) if !move_only && !self.scroll
                && (1..=self.rows.len()).contains(&self.at) => return Err(Self::forward_only()),
            Traverse(n) => return self.move_by(n.unsigned_abs() as usize, n < 0),
            Relative(n) => self.at.saturating_add_signed(n as isize),
            Absolute(n) if n < 0 => (self.rows.len() + 1).saturating_add_signed(n as isize),
            // ABSOLUTE re-fetches the target from its preceding position.
            // Even a repeated positive position requires a rewind.
            Absolute(n) if !self.scroll && n > 0 && n as usize == self.at && self.at <= self.rows.len() => {
                return Err(Self::forward_only());
            }
            Absolute(n) => n as usize,
        };
        self.move_by(self.at.abs_diff(target), target < self.at)?;
        self.move_by(0, false)
    }

    fn forward_only() -> error::Error {
        let mut report = Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            "cursor can only scan forward");
        report.hint = Some("Declare it with SCROLL option to enable backward scan.".into());
        report.into()
    }

    // Compute the physical span once for both FETCH and MOVE. A MOVE
    // updates the portal and command count without copying row payloads.
    fn move_by(&mut self, count: usize, backward: bool) -> error::Result<std::ops::Range<usize>> {
        if backward && !self.scroll && count != 0 {
            return Err(Self::forward_only());
        }
        if count == 0 {
            return Ok(if self.at == 0 || self.at > self.rows.len() { 0..0 } else { self.at - 1..self.at });
        }
        let end = self.rows.len();
        let rows = if backward {
            let high = self.at.saturating_sub(1);
            self.at = self.at.saturating_sub(count);
            self.at.saturating_sub(1)..high
        } else {
            let low = self.at.min(end);
            self.at = self.at.saturating_add(count).min(end + 1);
            low..self.at.min(end)
        };
        self.current = self.position.as_ref().and_then(|p| {
            self.rows.get(self.at.checked_sub(1)?)?.get(p.slot)?.as_i64().ok().flatten()
        });
        Ok(rows)
    }
}

pub(super) struct Info {
    statement: String,
    created: i64,
}

impl Info {
    pub(super) fn new(source: &[u8]) -> error::Result<Self> {
        let micros = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_micros();
        let created = sql_types::postgres::timestamp::from_unix(micros.try_into()?)
            .ok_or_else(sql_error::invalid_row)?;
        Ok(Self { statement: std::str::from_utf8(source)?.to_owned(), created })
    }

    pub(super) fn row(&self, name: &str, scroll: bool, hold: bool, binary: bool) -> Vec<ScalarValue> {
        use crate::system_view::text;
        vec![
            text(name), text(&self.statement), ScalarValue::boolean(hold), ScalarValue::boolean(binary),
            ScalarValue::boolean(scroll), ScalarValue::bigint(self.created),
        ]
    }
}

struct Portal {
    serial: u64,
    info: Info,
    state: State,
}

enum State {
    Opening,
    Running,
    Failed,
    Ready(Cursor),
    Bound,
    Executing,
}

impl Portal {
    fn cursor(&self) -> Option<&Cursor> {
        if let State::Ready(cursor) = &self.state { Some(cursor) } else { None }
    }

    fn cursor_mut(&mut self) -> Option<&mut Cursor> {
        if let State::Ready(cursor) = &mut self.state { Some(cursor) } else { None }
    }

    fn wire(&self) -> bool { matches!(self.state, State::Bound | State::Executing) }
}

#[derive(Default)]
pub(crate) struct Portals {
    entries: std::collections::BTreeMap<String, Portal>,
    serial: u64,
    savepoints: Vec<(Vec<u8>, u64)>,
    closed_wire: Vec<String>,
}

impl Portals {
    pub(super) fn columns(&self, name: &str) -> error::Result<Vec<crate::SelectColumn>> {
        let cursor = self.entries.get(name).and_then(Portal::cursor).ok_or_else(|| missing(name))?;
        Ok(cursor.columns.clone())
    }

    pub(super) fn uses(&self, oid: catalog::Oid) -> bool {
        self.entries.values().filter_map(Portal::cursor).any(|c| c.relations.contains(&oid))
    }

    fn advance(
        &mut self, name: &str, motion: parser::CursorMotion, move_only: bool, limit: usize,
        commands: &crate::rows::commands::HeapCommands, snapshot: impl FnOnce() -> error::Result<engine::Snapshot>,
    ) -> error::Result<std::ops::Range<usize>> {
        let cursor = self.entries.get_mut(name).and_then(Portal::cursor_mut).ok_or_else(|| missing(name))?;
        if cursor.lock_scan.is_some() { cursor.recheck_locked(motion, &snapshot()?)?; }
        let rows = cursor.move_to(motion, move_only)?;
        // Positions belong to portals. CLOSE, rollback and end-of-scan release
        // their page automatically. Readers on the same block share a buffer.
        if cursor.pinned_page(commands).is_some() {
            let pages = self.entries.values().filter_map(Portal::cursor).filter_map(|c| c.pinned_page(commands))
                .collect::<std::collections::BTreeSet<_>>();
            if pages.len() > limit {
                self.entries.get_mut(name).unwrap().state = State::Failed;
                return Err(Diagnostic::error(SqlState::INSUFFICIENT_RESOURCES, "no empty local buffer available").into());
            }
        }
        Ok(rows)
    }

    pub(super) fn has_active_portals(&self) -> bool {
        self.entries.values().any(|portal| portal.cursor().is_none_or(|c| c.retention != Retention::Held))
    }

    pub(super) fn end_transaction(&mut self, committed: bool) {
        self.entries.retain(|_, portal| {
            let Some(cursor) = portal.cursor_mut() else { return false };
            match cursor.retention {
                Retention::Held => true,
                Retention::OnCommit if committed => {
                    cursor.retention = Retention::Held;
                    true
                }
                _ => false,
            }
        });
        self.savepoints.clear();
        self.closed_wire.clear();
        self.serial = 0;
        for portal in self.entries.values_mut() { portal.serial = 0; }
    }

    pub(super) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push((name.to_vec(), self.serial));
    }

    pub(super) fn release(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(i);
        }
    }

    pub(super) fn rollback_to(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(i + 1);
            let serial = self.savepoints[i].1;
            // Rollback discards new portals but never reverses FETCH or CLOSE.
            self.remove_where(|portal| portal.serial > serial);
        }
    }

    fn remove_where(&mut self, drop: impl Fn(&Portal) -> bool) {
        self.entries.retain(|name, portal| {
            if !drop(portal) { return true; }
            if portal.wire() { self.closed_wire.push(name.clone()); }
            false
        });
    }

    pub(super) fn begin(&mut self, name: &str, source: &[u8]) -> error::Result<()> {
        if self.entries.contains_key(name) {
            return Err(Diagnostic::error(SqlState::DUPLICATE_CURSOR,
                format!(r#"cursor "{name}" already exists"#)).into());
        }
        let info = Info::new(source)?;
        self.serial += 1;
        self.entries.insert(name.to_owned(), Portal { serial: self.serial, info, state: State::Opening });
        Ok(())
    }

    pub(super) fn finish(&mut self, name: &str, result: error::Result<Cursor>) -> error::Result<()> {
        match result {
            Ok(cursor) => {
                self.entries.get_mut(name).ok_or_else(|| missing(name))?.state = State::Ready(cursor);
                Ok(())
            }
            Err(err) => {
                self.entries.remove(name);
                Err(err)
            }
        }
    }

    pub(super) fn close(&mut self, name: &str) -> error::Result<()> {
        if name.is_empty() {
            self.remove_where(|portal| matches!(portal.state, State::Ready(_) | State::Failed | State::Bound));
        } else {
            let portal = self.entries.get(name).ok_or_else(|| missing(name))?;
            if matches!(portal.state, State::Opening | State::Running | State::Executing) {
                return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                    format!(r#"cannot drop portal "{name}" while it is being set up"#)).into());
            }
            if portal.wire() { self.closed_wire.push(name.into()); }
            self.entries.remove(name);
        }
        Ok(())
    }
}

// SQL and procedural portals retain their own execution state. Read both
// registries at scan time so OPEN, CLOSE and rollback are visible immediately.
#[derive(Clone, Copy)]
pub(crate) struct View<'a> {
    pub(super) sql: &'a std::cell::RefCell<Portals>,
    pub(super) procedural: &'a super::portal::Portals,
}

impl View<'_> {
    pub(crate) fn rows(&self) -> Vec<Vec<ScalarValue>> {
        let mut rows = self.sql.borrow().entries.iter().map(|(name, portal)| {
            portal.info.row(name, portal.cursor().is_some_and(|cursor| cursor.scroll),
                portal.cursor().is_some_and(|cursor| cursor.retention != Retention::Transaction),
                portal.cursor().is_some_and(|cursor| cursor.binary))
        }).collect();
        self.procedural.append_rows(&mut rows);
        rows
    }
}

fn missing(name: &str) -> error::Error {
    Diagnostic::error(SqlState::INVALID_CURSOR_NAME, format!(r#"cursor "{name}" does not exist"#)).into()
}

impl Session {
    /// The wire store owns parameters and result formats. The session owns
    /// cursor names, query visibility, and cleanup on SQL CLOSE and rollback.
    pub fn bind_portal(&mut self, name: &str, sql: &[u8]) -> error::Result<()> {
        if name.is_empty() { self.forget_portal(name); }
        let portals = self.activity.cursors.get_mut();
        portals.begin(name, sql)?;
        portals.entries.get_mut(name).ok_or_else(|| missing(name))?.state = State::Bound;
        Ok(())
    }

    pub fn forget_portal(&mut self, name: &str) {
        let portals = self.activity.cursors.get_mut();
        if portals.entries.get(name).is_some_and(Portal::wire) { portals.entries.remove(name); }
    }

    pub fn clear_bound_portals(&mut self) {
        self.activity.cursors.get_mut().entries.retain(|_, portal| !portal.wire());
    }

    pub fn take_closed_portals(&mut self) -> Vec<String> {
        std::mem::take(&mut self.activity.cursors.get_mut().closed_wire)
    }

    pub fn with_portal<T>(&mut self, name: &str, run: impl FnOnce(&mut Self) -> error::Result<T>) -> error::Result<T> {
        let portal = self.activity.cursors.get_mut().entries.get_mut(name)
            .filter(|p| matches!(p.state, State::Bound)).ok_or_else(|| missing(name))?;
        portal.state = State::Executing;
        let result = run(self);
        if let Some(portal) = self.activity.cursors.get_mut().entries.get_mut(name) {
            if matches!(portal.state, State::Executing) { portal.state = State::Bound; }
        }
        result
    }


    fn cursor_table(&self, sources: &[Node]) -> error::Result<catalog::Relation> {
        let [source] = sources else { return Err(sql_error::unsupported()) };
        let table = source.as_named_query_table().ok_or_else(sql_error::unsupported)?;
        self.read_access()?.table(crate::TableReference {
            name: table.name.as_text(), schema: table.schema.map(Node::as_text),
        })
    }

    pub(in crate::session) fn close_cursor(&self, name: &str) -> error::Result<()> {
        if !name.is_empty() && self.portals.contains(name) {
            return self.portals.close(name, false);
        }
        self.activity.cursors.borrow_mut().close(name)?;
        if name.is_empty() { self.portals.close_all(); }
        Ok(())
    }

    pub(super) fn cursor(
        &mut self, command: &Node, source: &[u8],
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let name = std::str::from_utf8(command.as_text())?;
        if let Some(node) = command.cursor_query() {
            if command.cursor_hold() {
                self.check_restricted("create a cursor WITH HOLD")?;
                if node.contains_query_lock() {
                    let mut report = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                        "DECLARE CURSOR WITH HOLD ... FOR UPDATE is not supported");
                    report.detail = Some("Holdable cursors must be READ ONLY.".into());
                    return Err(report.into());
                }
            } else if self.active.is_none() {
                return Err(Diagnostic::error(SqlState::NO_ACTIVE_SQL_TRANSACTION,
                    "DECLARE CURSOR can only be used in transaction blocks").into());
            }
            if command.cursor_scroll() == Some(true) && node.contains_query_lock() {
                let mut report = Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                    "DECLARE SCROLL CURSOR ... FOR UPDATE is not supported");
                report.detail = Some("Scrollable cursors must be READ ONLY.".into());
                return Err(report.into());
            }
            let implicit = self.active.is_none();
            if implicit { self.begin()?; }
            let result = self.activity.cursors.get_mut().begin(name, source).and_then(|()| {
                let cursor = self.declare_cursor(node, source, command.cursor_scroll()).map(|mut cursor| {
                    cursor.binary = command.cursor_binary();
                    if command.cursor_hold() { cursor.retention = Retention::OnCommit; }
                    cursor
                });
                self.activity.cursors.get_mut().finish(name, cursor)
            });
            if implicit { self.finish_simple_block(result.is_ok())?; }
            result?;
            Ok(Reply::Command("DECLARE CURSOR", None))
        } else if let Some(parser::CursorCommand::Fetch { motion, .. }) = command.cursor_command() {
            if !matches!(motion, parser::CursorMotion::Traverse(0)) {
                self.materialize_cursor(name)?;
            }
            let limit = self.buffer_limit()?;
            let span = self.activity.cursors.borrow_mut().advance(name, motion, command.move_only(), limit,
                &self.commands.borrow(), || Ok(self.read_access()?.snapshot))?;
            if command.move_only() {
                return Ok(Reply::Command("MOVE", Some(span.len() as u64)));
            }
            let cursor = self.activity.cursors.get_mut().entries.get(name).and_then(Portal::cursor).ok_or_else(|| missing(name))?;
            let mut rows = cursor.rows[span].to_vec();
            if command.fetch_backward() { rows.reverse(); }
            // The cursor keeps its visible row versions. The physical command
            // word of each version can still change after DECLARE.
            if let Some((tablet, slots)) = &cursor.command_source {
                let commands = self.commands.borrow();
                let view = commands.cursor_view(cursor.command_mark);
                Cursor::resolve_commands(&mut rows, tablet, slots, view.as_ref().unwrap_or(&commands))?;
            }
            let count = rows.len() as u64;
            emit(&cursor.columns, rows, ObjectNames { labels: None, binary_cursor: cursor.binary })?;
            Ok(Reply::Command("FETCH", Some(count)))
        } else {
            self.close_cursor(name)?;
            Ok(Reply::Command(if name.is_empty() { "CLOSE CURSOR ALL" } else { "CLOSE CURSOR" }, None))
        }
    }

    fn materialize_cursor(&mut self, name: &str) -> error::Result<()> {
        let probe = self.cancellation_probe();
        let control = self.read_control(&probe).with_sort_target(self.sort_target());
        let checks = std::cell::RefCell::default();
        let changes = self.start_cursor(name, &self.read_access()?, control, Some(&checks))?;
        self.deferred.finish_command(checks.into_inner(), &self.activity.constraints);
        self.publish_read(changes, control)
    }

    // Execute against the DECLARE snapshot while its transaction still owns
    // the bindings. Only a successful commit promotes the buffered rows.
    pub(super) fn prepare_held_cursors(&mut self) -> error::Result<()> {
        let mut names: Vec<_> = self.activity.cursors.get_mut().entries.iter()
            .filter(|(_, p)| p.cursor().is_some_and(|c| c.retention == Retention::OnCommit))
            .map(|(name, p)| (p.serial, name.clone())).collect();
        names.sort_unstable();
        for (_, name) in names {
            // An earlier cursor may have closed another one through user SQL.
            if !self.activity.cursors.get_mut().entries.contains_key(&name) { continue; }
            self.materialize_cursor(&name)?;
            let cursor = self.activity.cursors.get_mut().entries.get_mut(&name)
                .and_then(Portal::cursor_mut).ok_or_else(|| missing(&name))?;
            cursor.relations.clear();
            if let Some((tablet, slots)) = cursor.command_source.take() {
                let commands = self.commands.borrow();
                let view = commands.cursor_view(cursor.command_mark);
                Cursor::resolve_commands(&mut cursor.rows, &tablet, &slots, view.as_ref().unwrap_or(&commands))?;
            }
        }
        Ok(())
    }

    fn declare_cursor(&mut self, node: &Node, source: &[u8], scroll: Option<bool>) -> error::Result<Cursor> {
        let tracked = Self::track_heap(&self.read_access()?, node);
        let query = crate::QuerySource {
            node: tracked.as_ref().map_or(node, |scan| &scan.query), source, settings: self.compile_settings(),
        };
        self.mode_fixed = true;
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        let mut locked_relations = Vec::new();
        let pending = if node.contains_query_lock() {
            self.locking_read(&mut |fields, batch, _| {
                if columns.is_empty() { columns.extend_from_slice(fields); }
                rows.extend(batch);
                Ok(())
            }, |access, _| {
                let plan = super::compile_read(access, query, super::Parameters::Simple)?;
                // An eager locking read has no PendingRead to retain its
                // bindings. Replace them on every statement retry.
                locked_relations = access.bindings.borrow().iter().map(|b| b.table.oid()).collect();
                Ok(super::ReadExecution::Ordinary(plan, Vec::new()))
            })?;
            None
        } else {
            let read = self.with_read_access(
                |access, _| super::compile_read(access, query, super::Parameters::Simple),
                |_, access, plan| Ok(Box::new(PendingRead {
                    plan, arguments: Vec::new(), bindings: access.bindings.take(), snapshot: access.snapshot.clone(),
                })),
            )?;
            columns.extend_from_slice(read.plan.columns());
            Some(read)
        };
        let mut cursor = self.ready_cursor(node, scroll, tracked, pending, columns, rows);
        cursor.relations.extend(locked_relations);
        let columns = &cursor.columns;
        if node.contains_query_lock() {
            let Some(select) = node.as_query() else { return Ok(cursor) };
            if select.lock().is_none() || select.with_clause().definitions().len() != 0 {
                return Ok(cursor);
            }
            let access = self.read_access()?;
            cursor.lock_targets = Self::locked_targets(&access, select);
            if cursor.command_source.is_some() && select.sources().len() == 1 {
                cursor.lock_scan = Some(LockScan { start: access.snapshot.current_write_position()?, skipped: 0 });
            }
            if cursor.position.is_some() || select.sources().len() != 1 { return Ok(cursor); }
            let table = self.cursor_table(select.sources())?;
            let codec = table.codec();
            let key = if table.primary_name.is_some() {
                match codec.primary_slots() { [slot] => Some(*slot), _ => None }
            } else {
                table.indexes().iter().find(|index| index.primary)
                    .and_then(|index| table.index_target(index.oid).ok())
                    .and_then(|target| table.unique_key(target.tablet)?.1)
                    .and_then(|slots| match slots.as_slice() { [slot] => Some(*slot), _ => None })
            };
            if let Some(slot) = key.filter(|_| !table.has_descendants()) {
                let key = &codec.columns()[slot];
                if let Some(slot) = columns.iter().position(|c|
                    !c.computed && (c.original_name == key.name || (c.original_name.is_empty() && c.name == key.name))) {
                    cursor.position = Some(Position {
                        relation: table.oid(), column: String::from_utf8(key.name.clone())?, slot,
                    });
                }
            }
        }
        Ok(cursor)
    }

    fn locked_targets(access: &super::Access<'_>, select: parser::query::Query<'_>) -> Option<Vec<catalog::Oid>> {
        let mut targets = Vec::new();
        for source in select.sources() {
            let table = source.as_named_query_table()?;
            let name = table.alias.unwrap_or(table.name).as_text();
            if !select.lock_targets().is_empty() && !select.lock_targets().iter().any(|t| t.as_text() == name) {
                continue;
            }
            let relation = access.table(crate::TableReference {
                name: table.name.as_text(), schema: table.schema.map(Node::as_text),
            }).ok()?;
            targets.push(relation.oid());
        }
        Some(targets)
    }

    fn track_heap(access: &super::Access<'_>, node: &Node) -> Option<HeapScan> {
        let q = node.as_query()?;
        // A CTE can shadow a catalog table. Never derive a write target
        // from a name unless the projection is over the base scan itself.
        if q.with_clause().definitions().len() != 0
            || q.order().any(|key| key.expression.column_path().is_none())
            || (q.order().len() != 0 && !node.contains_query_lock())
        {
            return None;
        }
        if !q.projections().all(|p| {
            let expr = p.expression().as_node();
            expr.column_path().is_some() || expr.wildcard_path().is_some()
        }) { return None; }
        let (name, qualifier) = match (q.sources(), q.lock_targets()) {
            ([source], _) => (source.as_named_query_table()?, None),
            (sources, [target]) => {
                let table = sources.iter().filter_map(Node::as_named_query_table)
                    .find(|t| t.alias.unwrap_or(t.name).as_text() == target.as_text())?;
                (table, Some(target))
            }
            _ => return None,
        };
        if !name.columns.is_empty() || name.snapshot.is_some() || name.sampling.is_some() { return None; }
        let table = access.positioned_table(crate::TableReference {
            name: name.name.as_text(), schema: name.schema.map(Node::as_text),
        }).ok()?;
        if !table.has_rowid() || table.is_partitioned() { return None; }
        let (origin, query) = if table.has_descendants() {
            let mut leaves = std::collections::BTreeMap::new();
            for leaf in table.leaves() {
                leaves.insert(leaf.oid().0, leaf.leaf().ok()?.base.tablet);
            }
            let query = node.with_cursor_column(qualifier, catalog::TABLE_OID_NAME)?;
            (HeapOrigin::Family(leaves), query.with_cursor_column(qualifier, catalog::ROWID_NAME)?)
        } else {
            (HeapOrigin::Single(table.leaf().ok()?.base.tablet), node.with_cursor_column(qualifier, catalog::ROWID_NAME)?)
        };
        Some(HeapScan { relation: table.oid(), origin, query })
    }

    fn ready_cursor(
        &self,
        node: &Node, scroll: Option<bool>, tracked: Option<HeapScan>, pending: Option<Box<PendingRead>>,
        mut columns: Vec<crate::SelectColumn>, rows: Vec<Vec<ScalarValue>>,
    ) -> Cursor {
        let relations = pending.iter().flat_map(|r| r.bindings.iter().map(|b| b.table.oid())).collect();
        // The last slot stays in the snapshot for MOVE and repeated writes.
        // FETCH and hold promotion remove it from client-visible rows.
        let position = tracked.as_ref().map(|scan| Position {
            relation: scan.relation, column: catalog::ROWID_NAME.to_owned(), slot: columns.len() - 1,
        });
        let command_source = tracked.map(|scan| {
            columns.pop();
            if matches!(scan.origin, HeapOrigin::Family(_)) { columns.pop(); }
            let slots = columns.iter().enumerate().filter_map(|(slot, column)| {
                let name = if column.original_name.is_empty() { &column.name } else { &column.original_name };
                (!column.computed && column.descriptor.sql_type.oid() == sql_types::Oid::CID
                    && matches!(name.as_slice(), b"cmin" | b"cmax")).then_some(slot)
            }).collect();
            (scan.origin, slots)
        });
        let scroll = scroll.unwrap_or_else(|| !node.contains_query_lock() && node.as_query().is_some_and(|q|
            q.order().len() != 0 || matches!(q.sources(), [source] if source.as_named_query_table().is_some())));
        Cursor { retention: Retention::Transaction, relations, pending, columns, rows, at: 0, scroll, binary: false, position, lock_targets: None, lock_scan: None, command_mark: self.commands.borrow().mark(), command_source, current: None }
    }

    fn buffer_limit(&self) -> error::Result<usize> {
        // An ordinary cursor must not initialize the temporary buffer pool.
        if let Some(limit) = self.local_buffers.get() {
            return Ok(*limit as usize);
        }
        match self.execution_settings().get(variables::Key::TempBuffers) {
            Some(variables::Value::Integer(n)) => Ok(*n as usize),
            _ => Err(sql_error::invalid_row()),
        }
    }

    // SQL routine arguments belong to the invocation. Keep owned values
    // beside the plan until a later FETCH starts the cursor.
    pub(in crate::session) fn declare_nested_cursor(
        &self, command: &Node, source: &[u8], access: &super::Access<'_>,
        parameters: super::Parameters<'_>, arguments: &[ScalarValue],
    ) -> error::Result<()> {
        let name = std::str::from_utf8(command.as_text())?;
        let node = command.cursor_query().ok_or_else(sql_error::unsupported)?;
        if command.cursor_hold() || node.contains_query_lock() { return Err(sql_error::unsupported()); }
        self.activity.cursors.borrow_mut().begin(name, source)?;
        let result = (|| {
            let tracked = Self::track_heap(access, node);
            let query = crate::QuerySource {
                node: tracked.as_ref().map_or(node, |scan| &scan.query), source, settings: self.compile_settings(),
            };
            let view = access.with_common(&[]);
            let plan = super::compile_read(&view, query, parameters)?;
            let columns = plan.columns().to_vec();
            let read = PendingRead { plan, arguments: arguments.to_vec(), bindings: view.bindings.take(), snapshot: view.snapshot.clone() };
            let mut cursor = self.ready_cursor(node, command.cursor_scroll(), tracked,
                Some(Box::new(read)), columns, Vec::new());
            cursor.binary = command.cursor_binary();
            Ok(cursor)
        })();
        self.activity.cursors.borrow_mut().finish(name, result)
    }

    pub(super) fn nested_cursor(
        &self, command: &Node, source: &[u8], access: &super::Access<'_>, control: executor::ExecContext<'_>,
        checks: Option<&std::cell::RefCell<crate::rows::DeferredChecks>>,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<u64> {
        let name = std::str::from_utf8(command.as_text())?;
        if command.cursor_query().is_some() {
            self.declare_nested_cursor(command, source, access, super::Parameters::Simple, &[])?;
        } else if let Some(parser::CursorCommand::Fetch { motion, .. }) = command.cursor_command() {
            if !matches!(motion, parser::CursorMotion::Traverse(0)) {
                if let Some(changed) = self.start_cursor(name, access, control, checks)? {
                    *settings = Some(changed);
                }
            }
            let rows = self.activity.cursors.borrow_mut().advance(name, motion, command.move_only(), self.buffer_limit()?, &self.commands.borrow(), || Ok(access.snapshot.clone()))?;
            return Ok(rows.len() as u64);
        } else {
            self.close_cursor(name)?;
        }
        Ok(0)
    }

    pub(super) fn start_cursor(
        &self, name: &str, access: &super::Access<'_>, control: executor::ExecContext<'_>,
        checks: Option<&std::cell::RefCell<crate::rows::DeferredChecks>>,
    ) -> error::Result<Option<Box<variables::SessionSettings>>> {
        // Release the registry borrow before calling user code. An executing
        // cursor stays visible to pg_cursors but is protected from CLOSE ALL.
        let mut cursor = {
            let mut portals = self.activity.cursors.borrow_mut();
            let portal = portals.entries.get_mut(name).ok_or_else(|| missing(name))?;
            match &portal.state {
                State::Ready(cursor) if cursor.pending.is_none() => return Ok(None),
                State::Ready(_) => {}
                State::Failed | State::Running => return Err(Diagnostic::error(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!(r#"portal "{name}" cannot be run"#)).into()),
                _ => return Err(missing(name)),
            }
            let State::Ready(cursor) = std::mem::replace(&mut portal.state, State::Running) else { unreachable!() };
            cursor
        };
        let result = (|| {
            let read = cursor.pending.take().ok_or_else(sql_error::invalid_row)?;
            let metadata = self.commands.borrow().cursor_view(cursor.command_mark).map(std::cell::RefCell::new);
            let mut view = access.with_common(&[]);
            if let Some(commands) = &metadata { view.commands = Some(commands); }
            view.snapshot = read.snapshot;
            view.bindings.replace(read.bindings);
            let mut functions = super::functions::Calls::new(self, &view);
            if let Some(checks) = checks { functions = functions.with_checks(checks); }
            let limit = super::output_batch_size(&read.plan, &view)?;
            functions.evaluate(|eval| {
                read.plan.execute(&read.arguments, &view, control, eval, |mut batches| {
                    while let Some(batch) = batches.next_batch(limit)? {
                        cursor.rows.extend(batch);
                    }
                    Ok(())
                })
            })?;
            Ok(functions.changes())
        })();
        let mut portals = self.activity.cursors.borrow_mut();
        let portal = portals.entries.get_mut(name).ok_or_else(|| missing(name))?;
        portal.state = if result.is_ok() { State::Ready(cursor) } else { State::Failed };
        result
    }

    pub(super) fn positioned_write(&self, node: &Node) -> error::Result<Option<Node>> {
        let Some(name) = node.current_of() else { return Ok(None) };
        let name = std::str::from_utf8(name)?;
        let portals = self.activity.cursors.borrow();
        let cursor = portals.entries.get(name).and_then(Portal::cursor).ok_or_else(|| missing(name))?;
        if cursor.retention == Retention::Held {
            return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cursor "{name}" is held from a previous transaction"#)).into());
        }
        let returning = node.returning_projection();
        let mutation = returning.as_ref().map_or(node, |(write, _)| write);
        let sources = mutation.as_update().map(|u| u.sources())
            .or_else(|| mutation.as_delete().map(|d| d.sources())).ok_or_else(sql_error::unsupported)?;
        let [source] = sources else { return Err(sql_error::unsupported()) };
        let target = source.as_named_query_table().ok_or_else(sql_error::unsupported)?;
        let table = self.read_access()?.positioned_table(crate::TableReference {
            name: target.name.as_text(), schema: target.schema.map(Node::as_text),
        })?;
        if let Some(targets) = &cursor.lock_targets {
            let count = targets.iter().filter(|oid| **oid == table.oid()).count();
            if count != 1 {
                let reason = if count == 0 { "does not have a FOR UPDATE/SHARE reference" }
                    else { "has multiple FOR UPDATE/SHARE references" };
                return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                    format!(r#"cursor "{name}" {reason} to table "{}""#, table.name)).into());
            }
        }
        let Some(key) = cursor.position.as_ref().filter(|p| p.relation == table.oid()) else {
            return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cursor "{name}" is not a simply updatable scan of table "{}""#, table.name)).into());
        };
        let value = cursor.current.ok_or_else(|| Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
            format!(r#"cursor "{name}" is not positioned on a row"#)))?;
        let source = if let Some((HeapOrigin::Family(leaves), _)) = &cursor.command_source {
            let oid = cursor.at.checked_sub(1).and_then(|i| cursor.rows.get(i))
                .and_then(|row| HeapOrigin::source(row)).filter(|oid| leaves.contains_key(oid))
                .ok_or_else(sql_error::invalid_row)?;
            Some(oid)
        } else { None };
        node.positioned_write_on(&key.column, value, source).map(Some).ok_or_else(sql_error::unsupported)
    }
}
