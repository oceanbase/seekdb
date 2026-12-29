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
use parser::{CursorMotion, Node};
use sql_error::{Diagnostic, SqlState};
use std::num::NonZeroUsize;
use values::ScalarValue;

struct HeapScan {
    relation: catalog::Oid,
    origin: HeapOrigin,
    query: Node,
}

// A local heap key is unique only within its source tablet. Family scans
// project the source OID immediately before that key.
enum HeapOrigin {
    Single,
    Family(std::collections::BTreeSet<u32>),
}

impl HeapOrigin {
    fn source(row: &[ScalarValue]) -> Option<u32> {
        u32::try_from(row.get(row.len().checked_sub(2)?)?.as_i64().ok()??).ok()
    }
}

// Keep the plan, its binding slots and its MVCC view together. DECLARE
// resolves names and takes relation locks without evaluating projections.
struct CursorRead {
    execution: executor::QueryExecution<crate::rows::BindingId, catalog::Oid, error::Error>,
    batch_size: NonZeroUsize,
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
    layouts: sql_spi::RecordLayouts,
    casts: super::record::RecordCasts,
    retention: Retention,
    relations: Vec<catalog::Oid>,
    read: Option<Box<CursorRead>>,
    columns: Vec<crate::SelectColumn>,
    rows: Vec<Vec<ScalarValue>>,
    // Zero is before the first row, len + 1 is after the last row.
    at: usize,
    scroll: bool,
    binary: bool,
    lock_scan: Option<LockScan>,
    position_source: Option<(catalog::Oid, HeapOrigin)>,
}

// Row marks are the executor's lock keys, including leaf identity when required.
// Only the portal sees the slots after the user projection.
struct LockedTarget {
    binding: crate::rows::Binding,
    slots: std::ops::Range<usize>,
}

impl LockedTarget {
    fn keys<'a>(&self, row: &'a [ScalarValue]) -> error::Result<&'a [ScalarValue]> {
        row.get(self.slots.clone()).ok_or_else(sql_error::invalid_row)
    }
}

struct LockScan {
    targets: Vec<LockedTarget>,
    start: engine::WritePosition,
    skipped: usize,
}

impl LockScan {
    fn retain(plan: &mut super::ReadPlan, access: &super::Access<'_>) -> error::Result<Option<Self>> {
        use physical_plan::{Operator, Projection};
        // Only the top-level row marks belong to this cursor. OFFSET and LIMIT
        // preserve the key slots. Never infer identity from a subquery's locks.
        let mut node = plan.root_mut();
        let mut prefix = None;
        loop {
            match node {
                Operator::Limit { input, .. } | Operator::Page { input, .. } => node = input,
                Operator::Projection { input, expressions: Projection::Prefix(width) } if prefix.is_none() => {
                    prefix = Some(width);
                    node = input;
                }
                Operator::LockRows { input, marks, .. } => {
                    let mut targets = Vec::with_capacity(marks.len());
                    for mark in marks.iter() {
                        let id = input.locking_table(mark.source).ok_or_else(sql_error::invalid_row)?;
                        let binding = access.binding(id)?.clone();
                        targets.push(LockedTarget { binding, slots: mark.slots.clone() });
                    }
                    if let Some(width) = prefix {
                        *width = marks.last().ok_or_else(sql_error::invalid_row)?.slots.end;
                    }
                    return Ok(Some(Self { targets, start: access.snapshot.current_write_position()?, skipped: 0 }));
                }
                _ => return Ok(None),
            }
        }
    }

    fn changed(&self, row: &[ScalarValue], snapshot: &engine::Snapshot) -> error::Result<bool> {
        for target in &self.targets {
            let (base, key) = target.binding.lock_key(target.keys(row)?)?;
            if snapshot.changed_since(base.tablet, &key, self.start)? { return Ok(true); }
        }
        Ok(false)
    }
}

impl Cursor {
    fn track(&mut self, tracked: Option<HeapScan>) {
        // The last slot stays in the snapshot for MOVE and repeated writes.
        // FETCH and hold promotion remove it from client-visible rows.
        self.position_source = tracked.map(|scan| {
            self.columns.pop();
            if matches!(scan.origin, HeapOrigin::Family(_)) { self.columns.pop(); }
            (scan.relation, scan.origin)
        });
    }

    // A negative absolute position needs the end of the stream. Every
    // other motion can stop at the requested row, without peeking ahead.
    fn read_through(&self, motion: CursorMotion) -> error::Result<usize> {
        use CursorMotion::*;
        match motion {
            Absolute(n) if n < 0 && !self.scroll => Err(Self::forward_only()),
            Absolute(n) if n < 0 => Ok(usize::MAX),
            Absolute(n) => Ok(n as usize),
            Traverse(n) | Relative(n) => Ok(self.at.saturating_add_signed(n as isize)),
        }
    }

    fn validate_records(&self, access: &super::Access<'_>, retain_layout: bool) -> error::Result<()> {
        let resolver = access.resolver()?;
        self.casts.validate(resolver, false)?;
        self.layouts.validate_except(
            |oid| retain_layout && self.columns.iter().any(|c| c.descriptor.sql_type.oid() == oid),
            |oid| Ok(resolver.composite_slots(oid)?),
        )
    }

    // A forward locking cursor must ignore versions this transaction has
    // since replaced or deleted. Only visit rows demanded by this motion:
    // an unread row may become visible again after ROLLBACK TO.
    fn recheck_locked(&mut self, motion: parser::CursorMotion, snapshot: &engine::Snapshot) -> error::Result<()> {
        use parser::CursorMotion::*;
        let Some(scan) = &mut self.lock_scan else { return Ok(()) };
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
                scan.skipped = 0;
                break;
            };
            if scan.changed(row, snapshot)? {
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
    Ready(Box<Cursor>),
    Bound(Vec<ScalarValue>),
    Executing,
}

impl Portal {
    fn cursor(&self) -> Option<&Cursor> {
        if let State::Ready(cursor) = &self.state { Some(cursor) } else { None }
    }

    fn cursor_mut(&mut self) -> Option<&mut Cursor> {
        if let State::Ready(cursor) = &mut self.state { Some(cursor) } else { None }
    }

    fn wire(&self) -> bool { matches!(self.state, State::Bound(_) | State::Executing) }
}

#[derive(Default)]
pub(crate) struct Portals {
    entries: std::collections::BTreeMap<String, Portal>,
    serial: u64,
    closed_wire: Vec<String>,
}

impl Portals {
    pub(super) fn holdable_names(&self) -> Vec<String> {
        let mut names: Vec<_> = self
            .entries
            .iter()
            .filter(|(_, p)| {
                p.cursor()
                    .is_some_and(|c| c.retention == Retention::OnCommit)
            })
            .map(|(name, p)| (p.serial, name.clone()))
            .collect();
        names.sort_unstable();
        names.into_iter().map(|(_, name)| name).collect()
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    pub(super) fn cursor_id(&self, name: &str) -> Option<u64> {
        self.entries
            .get(name)
            .filter(|p| p.cursor().is_some())
            .map(|p| p.serial)
    }

    pub(super) fn layouts(&self, name: &str) -> sql_spi::RecordLayouts {
        self.entries
            .get(name)
            .and_then(Portal::cursor)
            .map(|c| c.layouts.clone())
            .unwrap_or_default()
    }

    pub(super) fn columns(&self, name: &str) -> error::Result<Vec<crate::SelectColumn>> {
        let cursor = self.entries.get(name).and_then(Portal::cursor).ok_or_else(|| missing(name))?;
        Ok(cursor.columns.clone())
    }

    pub(super) fn uses(&self, oid: catalog::Oid) -> bool {
        self.entries.values().filter_map(Portal::cursor).any(|c| c.relations.contains(&oid))
    }

    fn advance(
        &mut self, name: &str, motion: parser::CursorMotion, move_only: bool,
        snapshot: impl FnOnce() -> error::Result<engine::Snapshot>,
    ) -> error::Result<std::ops::Range<usize>> {
        let cursor = self.entries.get_mut(name).and_then(Portal::cursor_mut).ok_or_else(|| missing(name))?;
        if cursor.lock_scan.is_some() { cursor.recheck_locked(motion, &snapshot()?)?; }
        cursor.move_to(motion, move_only)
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
        self.closed_wire.clear();
        self.serial = 0;
        for portal in self.entries.values_mut() { portal.serial = 0; }
    }

    pub(super) fn mark(&self) -> u64 {
        self.serial
    }

    pub(super) fn rollback(&mut self, serial: u64) {
        // Rollback discards new portals but never reverses FETCH or CLOSE.
        self.remove_where(|portal| portal.serial > serial);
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
                self.entries.get_mut(name).ok_or_else(|| missing(name))?.state = State::Ready(Box::new(cursor));
                Ok(())
            }
            Err(err) => {
                self.entries.remove(name);
                Err(err)
            }
        }
    }

    pub(super) fn close_single(&mut self, name: &str) -> error::Result<()> {
        let portal = self.entries.get(name).ok_or_else(|| missing(name))?;
        if matches!(portal.state, State::Opening | State::Running | State::Executing) {
            return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cannot drop portal "{name}" while it is being set up"#)).into());
        }
        if portal.wire() { self.closed_wire.push(name.into()); }
        self.entries.remove(name);
        Ok(())
    }

    pub(super) fn close(&mut self, name: &str) -> error::Result<()> {
        if name.is_empty() {
            self.remove_where(|portal| matches!(portal.state, State::Ready(_) | State::Failed | State::Bound(_)));
            Ok(())
        } else {
            self.close_single(name)
        }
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

fn missing_portal(name: &str) -> error::Error {
    Diagnostic::error(SqlState::INVALID_CURSOR_NAME, format!(r#"portal "{name}" does not exist"#)).into()
}

fn portal_busy(name: &str) -> error::Error {
    Diagnostic::error(
        SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!(r#"portal "{name}" cannot be run"#),
    )
    .into()
}

impl Session {
    fn reserve_portal(&self, name: &str, source: &[u8]) -> error::Result<()> {
        if !name.is_empty() && self.portals.contains(name) {
            return Err(Diagnostic::error(
                SqlState::DUPLICATE_CURSOR,
                format!(r#"cursor "{name}" already exists"#),
            )
            .into());
        }
        self.activity.cursors.borrow_mut().begin(name, source)
    }

    /// A bound portal owns typed parameters until CLOSE or transaction end.
    pub fn bind_portal(
        &mut self,
        name: &str,
        statement: Option<&super::PreparedStatement>,
        mut parameters: Vec<ScalarValue>,
    ) -> error::Result<()> {
        let sql = statement.map_or(&[][..], |stmt| stmt.sql.as_bytes());
        if let Some(stmt) = statement {
            let types = stmt.metadata.binding_parameters();
            if crate::relation_names::has_names(types, &parameters) {
                let access = self.read_access()?;
                parameters = crate::relation_names::bind(&access, types, &parameters)?.into_owned();
            }
        }
        if name.is_empty() { self.forget_portal(name); }
        self.reserve_portal(name, sql)?;
        self.activity
            .cursors
            .get_mut()
            .entries
            .get_mut(name)
            .ok_or_else(|| missing(name))?
            .state = State::Bound(parameters);
        Ok(())
    }

    /// Describe a non-wire portal (SQL `DECLARE` cursor or procedural `refcursor`)
    /// for Extended Query `Describe('P')`.
    pub fn describe_portal(
        &self,
        name: &str,
    ) -> error::Result<(Vec<crate::SelectColumn>, bool)> {
        if !name.is_empty() && self.portals.contains(name) {
            return Ok((self.portals.columns(name)?, false));
        }
        let portals = self.activity.cursors.borrow();
        let portal = portals.entries.get(name).ok_or_else(|| missing_portal(name))?;
        match &portal.state {
            State::Ready(cursor) => Ok((cursor.columns.clone(), cursor.binary)),
            State::Bound(_) => Err(missing_portal(name)),
            State::Opening | State::Running | State::Failed | State::Executing => {
                Err(portal_busy(name))
            }
        }
    }

    /// Extended Query `Close('P')`: idempotent on missing portals, unlike SQL `CLOSE`.
    pub fn close_wire_portal(&mut self, name: &str) -> error::Result<()> {
        if !name.is_empty() && self.portals.contains(name) {
            return self.portals.close(name, false);
        }
        let portals = self.activity.cursors.get_mut();
        if portals.contains(name) {
            return portals.close_single(name);
        }
        Ok(())
    }

    /// Extended Query `Execute` against a SQL `DECLARE` or procedural `refcursor` portal.
    /// Returns `(fetched_rows, portal_suspended)`.
    pub fn execute_cursor_portal(
        &mut self,
        name: &str,
        max_rows: i32,
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<ScalarValue>>,
            ObjectNames<'_>,
        ) -> error::Result<()>,
    ) -> error::Result<(u64, bool)> {
        let limit = if max_rows <= 0 { i64::MAX } else { i64::from(max_rows) };
        let motion = parser::CursorMotion::Traverse(limit);
        let fetched = if !name.is_empty() && self.portals.contains(name) {
            match self.run_cursor(
                parser::CursorCommand::Fetch {
                    name,
                    motion,
                    is_move: false,
                },
                emit,
            )? {
                Reply::Command("FETCH", Some(n)) => n,
                _ => 0,
            }
        } else {
            {
                let portals = self.activity.cursors.borrow();
                let portal = portals.entries.get(name).ok_or_else(|| missing_portal(name))?;
                match portal.state {
                    State::Ready(_) => {}
                    State::Opening | State::Running | State::Failed | State::Executing => {
                        return Err(portal_busy(name));
                    }
                    State::Bound(_) => return Err(missing_portal(name)),
                }
            }
            self.fetch_declared_cursor(name, motion, false, false, emit)?
        };
        Ok((fetched, max_rows > 0 && fetched == max_rows as u64))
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

    pub fn with_portal<T>(&mut self, name: &str, run: impl FnOnce(&mut Self, &[ScalarValue]) -> error::Result<T>) -> error::Result<T> {
        let portal = self.activity.cursors.get_mut().entries.get_mut(name).ok_or_else(|| missing(name))?;
        let State::Bound(values) = &mut portal.state else { return Err(missing(name)) };
        let values = std::mem::take(values);
        portal.state = State::Executing;
        let result = run(self, &values);
        if let Some(portal) = self.activity.cursors.get_mut().entries.get_mut(name) {
            if matches!(portal.state, State::Executing) { portal.state = State::Bound(values); }
        }
        result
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
            let result = self.reserve_portal(name, source).and_then(|()| {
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
            let move_only = command.move_only();
            let count = self.fetch_declared_cursor(name, motion, move_only, command.fetch_backward(), emit)?;
            Ok(Reply::Command(if move_only { "MOVE" } else { "FETCH" }, Some(count)))
        } else {
            self.close_cursor(name)?;
            Ok(Reply::Command(if name.is_empty() { "CLOSE CURSOR ALL" } else { "CLOSE CURSOR" }, None))
        }
    }

    fn fetch_declared_cursor(
        &mut self,
        name: &str,
        motion: parser::CursorMotion,
        move_only: bool,
        backward: bool,
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<ScalarValue>>,
            ObjectNames<'_>,
        ) -> error::Result<()>,
    ) -> error::Result<u64> {
        if !matches!(motion, parser::CursorMotion::Traverse(0)) {
            self.fill_cursor(name, motion)?;
        }
        let span = self.activity.cursors.borrow_mut().advance(
            name,
            motion,
            move_only,
            || Ok(self.read_access()?.snapshot),
        )?;
        if move_only {
            return Ok(span.len() as u64);
        }
        let portals = self.activity.cursors.borrow();
        let cursor = portals
            .entries
            .get(name)
            .and_then(Portal::cursor)
            .ok_or_else(|| missing(name))?;
        if !span.is_empty() {
            cursor.validate_records(&self.read_access()?, false)?;
        }
        let mut rows = if cursor.lock_scan.is_some() {
            cursor.rows[span]
                .iter()
                .map(|row| row[..cursor.columns.len()].to_vec())
                .collect()
        } else {
            cursor.rows[span].to_vec()
        };
        if backward {
            rows.reverse();
        }
        if cursor.position_source.is_some() {
            for row in &mut rows {
                row.truncate(cursor.columns.len());
            }
        }
        let count = rows.len() as u64;
        emit(
            &cursor.columns,
            rows,
            ObjectNames {
                labels: None,
                binary_cursor: cursor.binary,
            },
        )?;
        Ok(count)
    }

    fn fill_cursor(&mut self, name: &str, motion: CursorMotion) -> error::Result<()> {
        let probe = self.cancellation_probe();
        let active_workers = self.instance.active_workers.clone();
        let control = self.read_control(&probe, &active_workers).with_sort_target(self.sort_target());
        let checks = std::cell::RefCell::default();
        let changes = self.resume_cursor(name, motion, &self.read_access()?, control, Some(&checks))?;
        self.finish_command(checks.into_inner());
        self.publish_read(changes, control)
    }

    // Execute against the DECLARE snapshot while its transaction still owns
    // the bindings. Only a successful commit promotes the buffered rows.
    pub(super) fn prepare_held_cursors(&mut self) -> error::Result<()> {
        let names = self.activity.cursors.borrow().holdable_names();
        for name in names {
            // An earlier cursor may have closed another one through user SQL.
            if !self.activity.cursors.get_mut().entries.contains_key(&name) { continue; }
            self.fill_cursor(&name, CursorMotion::Traverse(i64::MAX))?;
            self.detach_cursor(&name)?;
        }
        Ok(())
    }

    pub(super) fn detach_cursor(&self, name: &str) -> error::Result<()> {
        let mut portals = self.activity.cursors.borrow_mut();
        let cursor = portals
            .entries
            .get_mut(name)
            .and_then(Portal::cursor_mut)
            .ok_or_else(|| missing(name))?;
        cursor.relations.clear();
        if cursor.position_source.take().is_some() {
            for row in &mut cursor.rows { row.truncate(cursor.columns.len()); }
        }
        Ok(())
    }

    fn declare_cursor(&mut self, node: &Node, source: &[u8], scroll: Option<bool>) -> error::Result<Cursor> {
        let locking = node.contains_query_lock();
        let tracked = if locking { None } else { Self::track_heap(&self.read_access()?, node) };
        let mut lock_scan = None;
        let query = crate::QuerySource {
            node: tracked.as_ref().map_or(node, |scan| &scan.query), source, settings: self.compile_settings(),
        };
        self.mode_fixed = true;
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        let mut locked_relations = Vec::new();
        let mut eager_casts = None;
        if !locking && node.requires_cte_materialization() {
            let mut casts = super::record::RecordCasts::default();
            self.describe_writable_query(query, super::Parameters::Simple, 0, &mut Vec::new(), &mut casts)?;
            eager_casts = Some(casts);
            let probe = self.cancellation_probe();
            let control = self
                .read_control(&probe, &self.instance.active_workers)
                .with_sort_target(self.sort_target());
            let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
            let checks = std::cell::RefCell::default();
            (columns, rows) = super::nested::NestedSql::new(self, tx, control).query(
                query,
                (super::Parameters::Simple, &[]),
                None,
                Some(&checks),
            )?;
            self.finish_command(checks.into_inner());
        } else if locking {
            self.locking_read(&mut |fields, batch, _| {
                if columns.is_empty() { columns.extend_from_slice(fields); }
                rows.extend(batch);
                Ok(())
            }, |access, _| {
                let mut plan = super::compile_read(access, query, super::Parameters::Simple)?;
                eager_casts = Some(super::record::RecordCasts::capture(access.resolver()?, &plan, true)?);
                lock_scan = LockScan::retain(&mut plan, access)?;
                // An eager locking read has no CursorRead to retain its
                // bindings. Replace them on every statement retry.
                locked_relations = access.bindings.borrow().iter().map(|b| b.table.oid()).collect();
                Ok(super::ReadExecution::Ordinary(plan, Vec::new()))
            })?;
        } else {
            let mut cursor = self.with_read_access(
                |access, _| super::compile_read(access, query, super::Parameters::Simple),
                |session, access, plan| session.query_cursor(access, node, scroll, plan, Vec::new()),
            )?;
            cursor.track(tracked);
            return Ok(cursor);
        }
        let mut cursor = Self::ready_cursor(
            &self.read_access()?, node, scroll, columns, rows, eager_casts.unwrap_or_default(), None,
        )?;
        cursor.track(tracked);
        cursor.relations.extend(locked_relations);
        cursor.lock_scan = lock_scan;
        Ok(cursor)
    }

    fn track_heap(access: &super::Access<'_>, node: &Node) -> Option<HeapScan> {
        let q = node.as_query()?;
        // A CTE can shadow a catalog table. Never derive a write target
        // from a name unless the projection is over the base scan itself.
        if q.with_clause().definitions().len() != 0 || q.order().len() != 0 { return None; }
        if !q.projections().all(|p| {
            let expr = p.expression().as_node();
            expr.column_path().is_some() || expr.wildcard_path().is_some()
        }) { return None; }
        let [source] = q.sources() else { return None };
        let name = source.as_named_query_table()?;
        if !name.columns.is_empty() || name.snapshot.is_some() || name.sampling.is_some() { return None; }
        let table = access.positioned_table((&name).into()).ok()?;
        if !table.has_rowid() || table.is_partitioned() { return None; }
        let (origin, query) = if table.has_descendants() {
            let leaves = table.leaves().iter().map(|leaf| leaf.oid().0).collect();
            let query = node.with_cursor_column(catalog::TABLE_OID_NAME)?;
            (HeapOrigin::Family(leaves), query.with_cursor_column(catalog::ROWID_NAME)?)
        } else {
            (HeapOrigin::Single, node.with_cursor_column(catalog::ROWID_NAME)?)
        };
        Some(HeapScan { relation: table.oid(), origin, query })
    }

    fn query_cursor(
        &self,
        access: &super::Access<'_>,
        node: &Node,
        scroll: Option<bool>,
        plan: super::ReadPlan,
        arguments: Vec<ScalarValue>,
    ) -> error::Result<Cursor> {
        let columns = plan.columns().to_vec();
        let casts = super::record::RecordCasts::capture(access.resolver()?, &plan, true)?;
        let scroll = scroll.or_else(|| {
            node.as_query().filter(|q| !q.sources().is_empty()).map(|_| plan.supports_backward_scan())
        });
        let control = executor::ExecContext::default().with_sort_target(self.sort_target());
        let read = Box::new(CursorRead {
            batch_size: super::output_batch_size(&plan, access)?,
            execution: executor::QueryExecution::start(
                plan.into_physical(), arguments, &access.memory.for_execution(control),
            ),
            bindings: access.bindings.take(),
            snapshot: access.snapshot.clone(),
        });
        Self::ready_cursor(access, node, scroll, columns, Vec::new(), casts, Some(read))
    }

    fn ready_cursor(
        access: &super::Access<'_>,
        node: &Node,
        scroll: Option<bool>,
        columns: Vec<crate::SelectColumn>,
        rows: Vec<Vec<ScalarValue>>,
        casts: super::record::RecordCasts,
        read: Option<Box<CursorRead>>,
    ) -> error::Result<Cursor> {
        let relations = read.iter().flat_map(|r| r.bindings.iter().map(|b| b.table.oid())).collect();
        let scroll = scroll.unwrap_or_else(|| !node.contains_query_lock() && node.as_query().is_some_and(|q|
            q.order().len() != 0 || matches!(q.sources(), [source] if source.as_named_query_table().is_some())));
        let resolver = access.resolver()?;
        let layouts = sql_spi::RecordLayouts::capture(
            columns.iter().map(|c| &c.descriptor.sql_type),
            |oid| Ok(resolver.composite_slots(oid)?),
        )?;
        Ok(Cursor {
            layouts,
            casts,
            retention: Retention::Transaction,
            relations,
            read,
            columns,
            rows,
            at: 0,
            scroll,
            binary: false,
            lock_scan: None,
            position_source: None,
        })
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
        self.reserve_portal(name, source)?;
        let result = (|| {
            let tracked = Self::track_heap(access, node);
            let query = crate::QuerySource {
                node: tracked.as_ref().map_or(node, |scan| &scan.query), source, settings: self.compile_settings(),
            };
            let view = access.with_common(&[]);
            let plan = super::compile_read(&view, query, parameters)?;
            let mut cursor = self.query_cursor(&view, node, command.cursor_scroll(), plan, arguments.to_vec())?;
            cursor.track(tracked);
            cursor.binary = command.cursor_binary();
            Ok(cursor)
        })();
        self.activity.cursors.borrow_mut().finish(name, result)
    }

    pub(super) fn fetch_sql_cursor(
        &self,
        name: &str,
        id: u64,
        motion: parser::CursorMotion,
        retain_layout: bool,
        access: &super::Access<'_>,
        control: executor::ExecContext<'_>,
    ) -> error::Result<(Vec<crate::SelectColumn>, Option<Vec<ScalarValue>>, u64)> {
        if self.activity.cursors.borrow().cursor_id(name) != Some(id) {
            return Err(missing(name));
        }
        self.resume_cursor(name, motion, access, control, None)?;
        let mut portals = self.activity.cursors.borrow_mut();
        let span = portals.advance(name, motion, false, || Ok(access.snapshot.clone()))?;
        let cursor = portals
            .entries
            .get(name)
            .and_then(Portal::cursor)
            .ok_or_else(|| missing(name))?;
        let value = if span.is_empty() {
            None
        } else {
            cursor.validate_records(access, retain_layout)?;
            Some(cursor.rows[span.start][..cursor.columns.len()].to_vec())
        };
        Ok((cursor.columns.clone(), value, span.len() as u64))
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
                if let Some(changed) = self.resume_cursor(name, motion, access, control, checks)? {
                    *settings = Some(changed);
                }
            }
            let rows = self.activity.cursors.borrow_mut().advance(name, motion, command.move_only(), || Ok(access.snapshot.clone()))?;
            return Ok(rows.len() as u64);
        } else {
            self.close_cursor(name)?;
        }
        Ok(0)
    }

    pub(super) fn resume_cursor(
        &self, name: &str, motion: CursorMotion, access: &super::Access<'_>, control: executor::ExecContext<'_>,
        checks: Option<&std::cell::RefCell<crate::rows::DeferredChecks>>,
    ) -> error::Result<Option<Box<variables::SessionSettings>>> {
        // Release the registry borrow before calling user code. An executing
        // cursor stays visible to pg_cursors but is protected from CLOSE ALL.
        let (mut cursor, target) = {
            let mut portals = self.activity.cursors.borrow_mut();
            let portal = portals.entries.get_mut(name).ok_or_else(|| missing(name))?;
            let target = match &portal.state {
                State::Ready(cursor) => {
                    let target = cursor.read_through(motion)?;
                    if cursor.read.is_none() || target <= cursor.rows.len() { return Ok(None); }
                    target
                }
                State::Failed | State::Running => return Err(Diagnostic::error(
                    SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    format!(r#"portal "{name}" cannot be run"#)).into()),
                _ => return Err(missing(name)),
            };
            let State::Ready(cursor) = std::mem::replace(&mut portal.state, State::Running) else { unreachable!() };
            (cursor, target)
        };
        let result = (|| {
            let mut read = cursor.read.take().ok_or_else(sql_error::invalid_row)?;
            let mut view = access.with_common(&[]);
            view.snapshot = read.snapshot.clone();
            view.bindings.replace(read.bindings);
            let mut functions = super::functions::Calls::new(self, &view);
            if let Some(checks) = checks { functions = functions.with_checks(checks); }
            let complete = functions.evaluate(|eval| {
                let mut batch = executor::RowBatch::new(read.batch_size);
                while let Some(remaining) = NonZeroUsize::new(target - cursor.rows.len()) {
                    batch.set_required_rows(remaining.min(read.batch_size));
                    read.execution.read_into(&view, control, eval, &mut batch)?;
                    if batch.is_empty() { return Ok(true); }
                    cursor.rows.extend(batch.drain());
                }
                Ok(false)
            })?;
            let changes = functions.changes();
            if !complete {
                read.bindings = view.bindings.into_inner();
                cursor.read = Some(read);
            }
            Ok(changes)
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
        let table = self.read_access()?.positioned_table((&target).into())?;
        let row = || cursor.at.checked_sub(1).and_then(|i| cursor.rows.get(i)).ok_or_else(|| Diagnostic::error(
            SqlState::INVALID_CURSOR_STATE, format!(r#"cursor "{name}" is not positioned on a row"#)));
        let unsupported = || Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
            format!(r#"cursor "{name}" is not a simply updatable scan of table "{}""#, table.name));
        let (column, value, source) = if let Some(scan) = &cursor.lock_scan {
            let mut targets = scan.targets.iter().filter(|t| t.binding.table.oid() == table.oid());
            let target = targets.next();
            if target.is_none() || targets.next().is_some() {
                let reason = if target.is_none() { "does not have a FOR UPDATE/SHARE reference" }
                    else { "has multiple FOR UPDATE/SHARE references" };
                return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                    format!(r#"cursor "{name}" {reason} to table "{}""#, table.name)).into());
            }
            let target = target.ok_or_else(unsupported)?;
            let keys = target.keys(row()?)?;
            let (base, key) = target.binding.lock_key(keys)?;
            if self.read_access()?.snapshot.deleted_since(base.tablet, &key, scan.start)? {
                return node.missing_current_row().map(Some).ok_or_else(sql_error::unsupported);
            }
            let (source, keys) = if table.has_descendants() || table.is_partitioned() {
                let (oid, rest) = keys.split_first().ok_or_else(unsupported)?;
                let id = oid.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(unsupported)?;
                (Some(u32::try_from(id)?), rest)
            } else { (None, keys) };
            let [value] = keys else { return Err(unsupported().into()) };
            let column = if table.has_rowid() {
                catalog::ROWID_NAME
            } else if source.is_none() && table.codec().compact_primary() {
                std::str::from_utf8(&table.codec().columns()[table.codec().primary_slot()].name)?
            } else { return Err(unsupported().into()) };
            (column, value, source)
        } else {
            let (_, origin) = cursor.position_source.as_ref().filter(|(oid, _)| *oid == table.oid())
                .ok_or_else(unsupported)?;
            let row = row()?;
            let source = match origin {
                HeapOrigin::Single => None,
                HeapOrigin::Family(leaves) => Some(HeapOrigin::source(row)
                    .filter(|oid| leaves.contains(oid)).ok_or_else(sql_error::invalid_row)?),
            };
            (catalog::ROWID_NAME, row.last().ok_or_else(sql_error::invalid_row)?, source)
        };
        let id = value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
        node.positioned_write_on(column, id, source).map(Some).ok_or_else(sql_error::unsupported)
    }
}
