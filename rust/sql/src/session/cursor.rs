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
use physical_plan::OperatorKind;
use super::{ObjectNames, OutputRow, Reply, Session};
use parser::Node;
use sql_error::{Diagnostic, SqlState};
use std::mem::size_of_val;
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

// Keep the plan, its binding slots and its MVCC view together. DECLARE
// resolves names and takes relation locks without evaluating projections.
use super::batches;

type Execution = executor::QueryExecution<crate::rows::BindingId, catalog::Oid, error::Error>;

enum Delivery<'a> {
    Retain,
    Move,
    Stream(&'a mut super::RowReceiver<'a>),
}

impl Delivery<'_> {
    fn buffered(move_only: bool) -> Self {
        if move_only { Self::Move } else { Self::Retain }
    }
}

// Keep each definition bound. The first scan opens its inputs only after
// the outer plan has resolved its bounds and actually requested a row.
struct CursorDefinitions {
    inputs: Vec<std::cell::RefCell<CursorInput>>,
    arguments: Vec<ScalarValue>,
}

struct CursorInput {
    relation: crate::rows::CommonRows,
    plan: Option<(super::ReadPlan, Vec<crate::rows::Binding>)>,
    retained: executor::Reservation,
}

impl CursorDefinitions {
    fn load(
        &self, slot: usize, session: &Session, access: &super::Access<'_>,
        control: executor::ExecContext<'_>, checks: Option<&std::cell::RefCell<crate::rows::DeferredChecks>>,
    ) -> error::Result<crate::rows::CommonRows> {
        let mut input = self.inputs.get(slot).ok_or_else(sql_error::invalid_row)?
            .try_borrow_mut().map_err(|_| sql_error::invalid_row())?;
        if let Some((plan, bindings)) = input.plan.take() {
            // Definitions can scan earlier definitions. Leave unrelated
            // branches unopened and share each completed result on rescan.
            let load = |prior| self.load(prior, session, access, control, checks);
            let mut scope = access.with_common(&[]);
            scope.load_common = Some(&load);
            scope.bindings.replace(bindings);
            session.check_worker_read(&scope, &plan)?;
            let mut functions = super::functions::Calls::new(session, &scope);
            if let Some(checks) = checks { functions = functions.with_checks(checks); }
            let (_, rows) = functions.evaluate(|eval| {
                super::nested::collect_read(&scope, &plan, &self.arguments, control, eval, None, None, Some(&mut input.retained))
            })?;
            input.relation.rows = rows.into();
        }
        Ok(input.relation.clone())
    }
}

struct ActiveRead {
    guests: super::functions::GuestInstances,
    execution: Execution,
    bindings: Vec<crate::rows::Binding>,
    snapshot: engine::Snapshot,
}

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
    layouts: sql_spi::RecordLayouts,
    casts: super::record::RecordCasts,
    retention: Retention,
    relations: Vec<catalog::Oid>,
    pending: Option<Box<PendingRead>>,
    active: Option<Box<ActiveRead>>,
    definitions: Option<Box<CursorDefinitions>>,
    batches: Option<batches::Batches>,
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
    snapshot: engine::Snapshot,
    mode: engine::RowLockMode,
    recheck: bool,
}

struct LockScan {
    targets: Vec<LockedTarget>,
    start: engine::WritePosition,
}

impl LockScan {
    fn bind(plan: &mut super::ReadPlan, access: &super::Access<'_>, positioned: bool) -> error::Result<Option<Self>> {
        if !plan.locks_rows { return Ok(None); }
        // A view can introduce locks without giving its caller a CURRENT OF target.
        let targets = if positioned { Self::retain_targets(plan, access)? } else { Vec::new() };
        Ok(Some(Self { targets, start: access.snapshot.current_write_position()? }))
    }

    fn retain_targets(plan: &mut super::ReadPlan, access: &super::Access<'_>) -> error::Result<Vec<LockedTarget>> {
        use physical_plan::{Operator, Projection};
        // Only the top-level row marks belong to this cursor. OFFSET and LIMIT
        // preserve the key slots. Never infer identity from a subquery's locks.
        let mut node = plan.root();
        let mut prefix = false;
        loop {
            match node {
                Operator { kind: OperatorKind::Limit { input, .. }, .. } | Operator { kind: OperatorKind::Page { input, .. }, .. } => node = input,
                Operator { kind: OperatorKind::Projection { input, expressions: Projection::Prefix(_) }, .. } if !prefix => {
                    prefix = true;
                    node = input;
                }
                Operator { kind: OperatorKind::LockRows { input, marks, policy }, .. } => {
                    let mut targets = Vec::with_capacity(marks.len());
                    for mark in marks.iter() {
                        let id = input.locking_table(mark.source).ok_or_else(sql_error::invalid_row)?;
                        executor::ScanReader::prepare_row_lock(access, id)?;
                        let binding = access.binding(id)?.clone();
                        targets.push(LockedTarget {
                            binding, slots: mark.slots.clone(), snapshot: access.snapshot.clone(),
                            mode: crate::rows::row_lock_mode(*policy), recheck: false,
                        });
                    }
                    if prefix {
                        let width = marks.last().ok_or_else(sql_error::invalid_row)?.slots.end;
                        let columns = node.output.columns().get(..width).ok_or_else(sql_error::invalid_row)?;
                        plan.retain_cursor_keys(sql_types::RowLayout::new(columns.to_vec()))?;
                    }
                    return Ok(targets);
                }
                _ => return Ok(Vec::new()),
            }
        }
    }
}

impl Cursor {
    fn len(&self) -> usize {
        self.batches.as_ref().map_or(self.rows.len(), batches::Batches::len)
    }

    fn at_row(&self, index: usize) -> error::Result<OutputRow<'_>> {
        if let Some(batches) = &self.batches {
            return batches.at(index);
        }
        self.rows.get(index).map(|row| OutputRow::materialized(row)).ok_or_else(sql_error::invalid_row)
    }

    fn projected(&self, index: usize) -> error::Result<OutputRow<'_>> {
        self.at_row(index)?.prefix(self.columns.len())
    }

    fn target(&self, motion: Option<parser::CursorMotion>) -> usize {
        use parser::CursorMotion::*;
        match motion {
            None => usize::MAX,
            Some(Absolute(n)) if n < 0 => usize::MAX,
            Some(Absolute(n)) => n as usize,
            Some(Traverse(n) | Relative(n)) if n > 0 => self.at.saturating_add(n as usize),
            _ => 0,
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

    fn discard_past(&mut self) {
        if !self.scroll && self.retention == Retention::Transaction {
            if let Some(batches) = &mut self.batches {
                // CURRENT OF can still need the last delivered position.
                batches.discard_before(self.at.saturating_sub(1));
            }
        }
    }

    fn move_to(&mut self, motion: parser::CursorMotion, move_only: bool) -> error::Result<std::ops::Range<usize>> {
        use parser::CursorMotion::*;
        let target = match motion {
            // MOVE 0 only tests the position. FETCH 0 must revisit the
            // current tuple, which a forward-only scan cannot do.
            Traverse(0) | Relative(0) if !move_only && !self.scroll
                && (1..=self.len()).contains(&self.at) => return Err(Self::forward_only()),
            Traverse(n) => return self.move_by(n.unsigned_abs() as usize, n < 0),
            Relative(n) => self.at.saturating_add_signed(n as isize),
            Absolute(n) if n < 0 => (self.len() + 1).saturating_add_signed(n as isize),
            Absolute(n) => n as usize,
        };
        // Both spellings of ABSOLUTE re-fetch the target from its predecessor.
        if !self.scroll && matches!(motion, Absolute(_)) && target == self.at
            && (1..=self.len()).contains(&target)
        {
            return Err(Self::forward_only());
        }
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
            return Ok(if self.at == 0 || self.at > self.len() { 0..0 } else { self.at - 1..self.at });
        }
        let end = self.len();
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
    // Bind and the first bounded Execute can straddle a savepoint.
    started: u64,
    // Origin survives transitions through Running, Ready and Failed.
    wire: bool,
    info: Info,
    state: State,
}

enum State {
    Opening,
    Running,
    Failed,
    Ready(Box<Cursor>),
    Bound(Vec<ScalarValue>),
    Buffered(Box<BufferedResult>),
    Executing,
}

// Commands such as RETURNING execute exactly once. Only completed rows
// may survive a pause, together with the labels from their statement.
pub(super) struct BoundOutput<'a> {
    pub(super) name: &'a str,
    completed: Option<(Vec<Vec<ScalarValue>>, super::SavedLabels)>,
}

impl BoundOutput<'_> {
    pub(super) fn deliver(
        portal: Option<&mut Self>, emit: &mut impl FnMut(
            &[crate::SelectColumn], Option<OutputRow<'_>>, ObjectNames<'_>,
        ) -> error::Result<()>,
        (columns, rows): super::QueryRows, labels: super::SavedLabels,
    ) -> error::Result<()> {
        if let Some(portal) = portal {
            // Bind already owns the validated result descriptor. Move the
            // materialized rows into the portal without cloning their values.
            portal.completed = Some((rows, labels));
            Ok(())
        } else {
            super::emit_materialized(emit, &columns, rows, ObjectNames::new(Some(super::Labels::Saved(&labels))))
        }
    }
}

// A FETCH can change search_path between rows. Keep the names that
// applied at delivery, sharing them across consecutive identical results.
struct LabelRun {
    first: usize,
    labels: super::SavedLabels,
    bytes: usize,
}

impl LabelRun {
    fn save(
        runs: &mut Vec<Self>, first: usize, labels: super::SavedLabels, held: &mut executor::Reservation,
    ) -> error::Result<()> {
        if let Some(previous) = runs.last() {
            if previous.labels.objects == labels.objects && previous.labels.records == labels.records {
                return Ok(());
            }
        } else if labels.objects.is_empty() && labels.records.is_empty() {
            return Ok(());
        }
        held.reserve_slot(runs)?;
        let mut bytes = 0usize;
        for (key, value) in &labels.objects {
            bytes = bytes.saturating_add(size_of_val(key) + size_of_val(value) + value.capacity());
        }
        for (key, value) in &labels.records {
            bytes = bytes.saturating_add(size_of_val(key) + size_of_val(value) + value.capacity() * size_of::<sql_types::Oid>());
        }
        held.grow(bytes)?;
        runs.push(Self { first, labels, bytes });
        Ok(())
    }
}

struct BufferedResult {
    rows: std::iter::Enumerate<std::vec::IntoIter<Vec<ScalarValue>>>,
    labels: std::vec::IntoIter<LabelRun>,
    command: Option<Reply>,
    held: executor::Reservation,
}

impl BufferedResult {
    fn fetch(
        &mut self, columns: &[crate::SelectColumn], max_rows: i32,
        control: executor::ExecContext<'_>,
        emit: &mut impl FnMut(&[crate::SelectColumn], Option<OutputRow<'_>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Option<Reply>> {
        let mut count = 0;
        control.check()?;
        while max_rows == 0 || count < max_rows {
            let Some((index, row)) = self.rows.next() else {
                if count == 0 { emit(columns, None, ObjectNames::new(None))?; }
                return Ok(self.command.take());
            };
            let run = self.labels.as_slice().first().filter(|run| run.first <= index);
            let names = ObjectNames::new(run.map(|run| super::Labels::Saved(&run.labels)));
            emit(columns, Some(OutputRow::materialized(&row)), names)?;
            control.check()?;
            self.held.release_row(&row);
            if self.rows.len() == 0 || self.labels.as_slice().get(1).is_some_and(|next| next.first == index + 1) {
                if let Some(current) = self.labels.next() { self.held.release(current.bytes); }
            }
            count += 1;
        }
        Ok(None)
    }
}

impl Portal {
    fn cursor(&self) -> Option<&Cursor> {
        if let State::Ready(cursor) = &self.state { Some(cursor) } else { None }
    }

    fn cursor_mut(&mut self) -> Option<&mut Cursor> {
        if let State::Ready(cursor) = &mut self.state { Some(cursor) } else { None }
    }

    fn wire(&self) -> bool { self.wire }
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
    ) -> error::Result<std::ops::Range<usize>> {
        let cursor = self.entries.get_mut(name).and_then(Portal::cursor_mut).ok_or_else(|| missing(name))?;
        let span = cursor.move_to(motion, move_only)?;
        // A negative absolute position can exhaust the producer while
        // retaining a suffix. MOVE can release its prefix immediately.
        if move_only { cursor.discard_past(); }
        Ok(span)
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
        // FETCH positions survive a savepoint, but row locks acquired
        // after that savepoint may have been released.
        for portal in self.entries.values_mut() {
            if portal.started > serial && matches!(portal.state, State::Ready(_) | State::Buffered(_)) {
                // The portal survives, but its execution snapshot was rolled back.
                portal.state = State::Failed;
            }
            if let Some(scan) = portal.cursor_mut().and_then(|cursor| cursor.lock_scan.as_mut()) {
                for target in &mut scan.targets { target.recheck = true; }
            }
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
        self.entries.insert(name.to_owned(), Portal { serial: self.serial, started: 0, info, wire: false, state: State::Opening });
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

    fn remove_single(&mut self, name: &str) -> error::Result<Portal> {
        let portal = self.entries.get(name).ok_or_else(|| missing(name))?;
        if matches!(portal.state, State::Opening | State::Running | State::Executing) {
            return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cannot drop portal "{name}" while it is being set up"#)).into());
        }
        self.entries.remove(name).ok_or_else(|| missing(name))
    }

    pub(super) fn close(&mut self, name: &str) -> error::Result<()> {
        if name.is_empty() {
            self.remove_where(|portal| matches!(portal.state, State::Ready(_) | State::Failed | State::Bound(_) | State::Buffered(_)));
            Ok(())
        } else {
            if self.remove_single(name)?.wire() { self.closed_wire.push(name.into()); }
            Ok(())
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
        let portal = self.activity.cursors.get_mut().entries.get_mut(name).ok_or_else(|| missing(name))?;
        portal.wire = true;
        portal.state = State::Bound(parameters);
        Ok(())
    }

    pub(super) fn resumable_with(query: crate::QuerySource<'_>, values: &[ScalarValue]) -> bool {
        let clause = query.node.with_clause();
        if clause.is_recursive() {
            return values.is_empty() && clause.definitions().len() == 1
                && !query.node.contains_query_lock() && !super::write::commands::has_commands(query);
        }
        Self::cursor_definitions(query)
    }

    fn cursor_definitions(query: crate::QuerySource<'_>) -> bool {
        let clause = query.node.materialized_with_clause();
        !clause.is_recursive() && !query.node.contains_query_lock()
            && !super::write::commands::has_commands(query)
            && clause.definitions().all(|def| def.query.as_query().is_some()
                && !def.query.requires_cte_materialization())
    }

    fn declare_with_inputs(
        &mut self, query: crate::QuerySource<'_>, scroll: Option<bool>,
        prepared: Option<(&super::PreparedMetadata, &[ScalarValue])>,
    ) -> error::Result<Cursor> {
        let (types, values) = super::execution_parameters(prepared);
        self.with_read_access(
            |access, _| {
                let mut casts = super::record::RecordCasts::default();
                let mut plans = Vec::new();
                let inputs = super::write::cte::walk_definitions(
                    access, query, types, executor::ExecContext::default(), &query.node.required_ctes(),
                    |scope, part| {
                        let plan = super::compile_read(scope, part, types)?;
                        casts.include(scope.resolver()?, &plan, true)?;
                        let columns = plan.columns().to_vec();
                        plans.push((scope.common.len(), plan, scope.bindings.take()));
                        Ok((columns, Vec::new()))
                    },
                )?;
                let body = query.node.without_with_clause();
                let scope = access.with_common(&inputs);
                let plan = super::compile_read(&scope, crate::QuerySource { node: &body, ..query }, types)?;
                if let Some((metadata, _)) = prepared {
                    metadata.records.validate(access.resolver()?, true)?;
                    metadata.validate_result(plan.columns())?;
                }
                casts.include(scope.resolver()?, &plan, true)?;
                let arguments = crate::relation_names::bind(access, types, values)?.into_owned();
                Ok((plan, arguments, scope.bindings.take(), inputs, plans, casts))
            },
            |session, access, (plan, arguments, bindings, inputs, plans, casts)| {
                session.check_worker_read(access, &plan)?;
                let columns = plan.columns().to_vec();
                let locks = plan.locks_rows || plans.iter().any(|(_, plan, _)| plan.locks_rows);
                let mut definitions = CursorDefinitions {
                    inputs: inputs.into_iter().map(|relation| std::cell::RefCell::new(CursorInput {
                        relation, plan: None, retained: access.memory.reserve(),
                    })).collect(),
                    arguments: arguments.clone(),
                };
                let pending = PendingRead { plan, arguments, bindings, snapshot: access.snapshot.clone() };
                let mut cursor = Self::ready_cursor(access, query.node, scroll, None,
                    Some(Box::new(pending)), columns, Vec::new())?;
                if locks {
                    // Locks introduced by views do not provide a CURRENT OF target.
                    cursor.lock_scan = Some(LockScan {
                        targets: Vec::new(), start: access.snapshot.current_write_position()?,
                    });
                }
                for (slot, plan, tables) in plans {
                    cursor.relations.extend(tables.iter().map(|table| table.table.oid()));
                    definitions.inputs.get_mut(slot).ok_or_else(sql_error::invalid_row)?
                        .get_mut().plan = Some((plan, tables));
                }
                cursor.casts = casts;
                cursor.definitions = Some(Box::new(definitions));
                Ok(cursor)
            },
        )
    }

    /// Bind owns typed values until the first Execute. A limited read then
    /// owns the same plan, snapshot and operator state as a SQL cursor.
    pub(super) fn open_bound_read(
        &mut self, name: &str, query: crate::QuerySource<'_>,
        metadata: &super::PreparedMetadata, values: &[ScalarValue], named: bool,
    ) -> error::Result<()> {
        self.mode_fixed = true;
        if query.node.requires_cte_materialization() {
            let cursor = if query.node.with_clause().is_recursive() {
                let cursor = self.declare_cursor(query.node, query.source, Some(false))?;
                metadata.validate_result(&cursor.columns)?;
                Ok(cursor)
            } else {
                self.declare_with_inputs(query, Some(false), Some((metadata, values)))
            };
            return self.activity.cursors.get_mut().finish(name, cursor);
        }
        let types = metadata.binding_parameters();
        let cursor = self.with_read_access(
            |access, _| {
                if named {
                    return super::named_read(access, query, metadata, values);
                }
                metadata.records.validate(access.resolver()?, true)?;
                let plan = super::plan_read(access, query, types, super::ScanParameters::Execute(values))?;
                metadata.validate_result(plan.columns())?;
                let arguments = crate::relation_names::bind(access, types, values)?.into_owned();
                Ok(super::ReadExecution::Ordinary(plan, arguments))
            },
            |session, access, mut execution| {
                let calls = super::functions::Calls::new(session, access);
                super::prepared::keys::initialize(&mut execution, access, &calls)?;
                let (mut plan, arguments) = match execution {
                    super::ReadExecution::Prepared(plan, arguments, choice) => {
                        choice.record();
                        (plan, arguments)
                    }
                    super::ReadExecution::Ordinary(plan, arguments) => (plan, arguments),
                    super::ReadExecution::Point(..) => return Err(sql_error::invalid_row()),
                };
                let locks = LockScan::bind(&mut plan, access, query.node.contains_query_lock())?;
                let columns = plan.columns().to_vec();
                let pending = PendingRead {
                    plan, arguments, bindings: access.bindings.take(), snapshot: access.snapshot.clone(),
                };
                let mut cursor = Self::ready_cursor(access, query.node, Some(false), None,
                    Some(Box::new(pending)), columns, Vec::new())?;
                cursor.lock_scan = locks;
                Ok(cursor)
            },
        );
        self.activity.cursors.get_mut().finish(name, cursor)
    }

    pub fn bound_cursor_active(&self, name: &str) -> bool {
        self.activity.cursors.borrow().entries.get(name)
            .is_some_and(|portal| portal.wire && matches!(portal.state, State::Ready(_) | State::Buffered(_)))
    }

    /// None indicates PortalSuspended. An unlimited continuation drains
    /// the same execution, even after a Sync inside an explicit transaction.
    pub fn execute_bound_cursor(
        &mut self, name: &str, statement: &super::PreparedStatement, max_rows: i32,
        mut emit: impl FnMut(&[crate::SelectColumn], Option<OutputRow<'_>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Option<Reply>> {
        let probe = self.cancellation_probe();
        let active_workers = self.instance.active_workers.clone();
        let control = self.read_control(&probe, &active_workers);
        if !self.bound_cursor_active(name) {
            if self.active.is_none() {
                self.begin()?;
                self.implicit_block = true;
            }
            self.with_portal(name, |session, values| {
                let portals = session.activity.cursors.get_mut();
                portals.serial += 1;
                portals.entries.get_mut(name).ok_or_else(|| missing(name))?.started = portals.serial;
                let mut output = BoundOutput { name, completed: None };
                let mut held = session.memory.reserve();
                let mut rows = Vec::new();
                let mut labels = Vec::new();
                let reply = session.query_to(statement.sql.as_bytes(), Some((&statement.metadata, values)), false,
                    Some(&mut output), |columns, row, names| {
                        // FETCH can refer to a cursor redeclared since Parse.
                        statement.metadata.validate_result(columns)?;
                        if let Some(row) = row {
                            control.check()?;
                            held.reserve_slot(&mut rows)?;
                            let row = row.retain()?;
                            held.retain_row(&row)?;
                            match names.labels {
                                Some(super::Labels::Live(_)) => {
                                    let mut saved = super::SavedLabels::default();
                                    super::write::capture_labels(&mut saved, columns, std::iter::once(row.as_slice()), names)?;
                                    LabelRun::save(&mut labels, rows.len(), saved, &mut held)?;
                                }
                                Some(super::Labels::Saved(saved)) if labels.is_empty() => {
                                    LabelRun::save(&mut labels, rows.len(), saved.clone(), &mut held)?;
                                }
                                _ => {}
                            }
                            rows.push(row);
                        }
                        Ok(())
                    })?;
                let portal = session.activity.cursors.get_mut().entries.get_mut(name).ok_or_else(|| missing(name))?;
                if matches!(portal.state, State::Executing) {
                    if let Some((completed, saved)) = output.completed {
                        held.grow(completed.capacity().saturating_mul(size_of::<Vec<ScalarValue>>()))?;
                        for row in &completed { held.retain_row(row)?; }
                        rows = completed;
                        LabelRun::save(&mut labels, 0, saved, &mut held)?;
                    }
                    portal.state = State::Buffered(Box::new(BufferedResult {
                        rows: rows.into_iter().enumerate(), labels: labels.into_iter(), command: Some(reply), held,
                    }));
                }
                Ok(())
            })?;
        } else {
            self.reset_wait_limits();
        }
        let portal = self.activity.cursors.get_mut().entries.get_mut(name).ok_or_else(|| missing(name))?;
        if let State::Buffered(result) = &mut portal.state {
            let reply = result.fetch(&statement.metadata.columns, max_rows, control, &mut emit);
            if !matches!(reply, Ok(None)) {
                // The wire store tracks completion. Release even the row
                // directory and saved labels now, without waiting for Close.
                portal.state = if reply.is_ok() { State::Bound(Vec::new()) } else { State::Failed };
            }
            return reply;
        }
        let (_, suspended) = self.fetch_portal(name, max_rows, &mut emit)?;
        Ok((!suspended).then_some(Reply::Rows))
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
            State::Bound(_) | State::Buffered(_) => Err(missing_portal(name)),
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
            // Protocol Close already removes the wire binding synchronously.
            portals.remove_single(name)?;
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
            Option<OutputRow<'_>>,
            ObjectNames<'_>,
        ) -> error::Result<()>,
    ) -> error::Result<(u64, bool)> {
        self.reset_wait_limits();
        self.fetch_portal(name, max_rows, emit)
    }

    fn fetch_portal(
        &mut self, name: &str, max_rows: i32,
        emit: &mut impl FnMut(&[crate::SelectColumn], Option<OutputRow<'_>>, ObjectNames<'_>) -> error::Result<()>,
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
                    State::Bound(_) | State::Buffered(_) => return Err(missing_portal(name)),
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
        if matches!(portal.state, State::Failed) { return Err(portal_busy(name)); }
        let State::Bound(values) = &mut portal.state else { return Err(missing(name)) };
        let values = std::mem::take(values);
        portal.state = State::Executing;
        let result = run(self, &values);
        if let Some(portal) = self.activity.cursors.get_mut().entries.get_mut(name) {
            if matches!(portal.state, State::Executing) {
                // ROLLBACK TO preserves previously bound portals. A failed
                // execution must not replay writes or volatile expressions.
                portal.state = if result.is_ok() { State::Bound(values) } else { State::Failed };
            }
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
        emit: &mut impl FnMut(&[crate::SelectColumn], Option<OutputRow<'_>>, ObjectNames<'_>) -> error::Result<()>,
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
            Option<OutputRow<'_>>,
            ObjectNames<'_>,
        ) -> error::Result<()>,
    ) -> error::Result<u64> {
        // Only a live, forward-only traversal can forget already delivered
        // rows. A backward/absolute seek may still need the retained suffix.
        let stream = !move_only && matches!(motion, parser::CursorMotion::Traverse(n) if n > 0)
            && self.activity.cursors.borrow().entries.get(name).and_then(Portal::cursor)
                .is_some_and(|cursor| !cursor.scroll && cursor.retention == Retention::Transaction
                    && cursor.at == cursor.len() && (cursor.pending.is_some() || cursor.active.is_some()));
        if !matches!(motion, parser::CursorMotion::Traverse(0)) {
            let delivery = if stream { Delivery::Stream(emit) } else { Delivery::buffered(move_only) };
            self.materialize_cursor(name, Some(motion), delivery)?;
        }
        let span = self.activity.cursors.borrow_mut().advance(name, motion, move_only)?;
        if move_only || (stream && !span.is_empty()) {
            return Ok(span.len() as u64);
        }
        let portals = self.activity.cursors.borrow();
        let cursor = portals
            .entries
            .get(name)
            .and_then(Portal::cursor)
            .ok_or_else(|| missing(name))?;
        let access = self.read_access()?;
        if !span.is_empty() {
            cursor.validate_records(&access, false)?;
        }
        let names = ObjectNames { binary_cursor: cursor.binary, ..self.object_names(&access) };
        let count = span.len() as u64;
        if span.is_empty() {
            emit(&cursor.columns, None, names)?;
        }
        let mut span = span;
        while let Some(index) = if backward { span.next_back() } else { span.next() } {
            emit(&cursor.columns, Some(cursor.projected(index)?), names)?;
        }
        if !cursor.scroll {
            drop(portals);
            if let Some(cursor) = self.activity.cursors.borrow_mut().entries.get_mut(name).and_then(Portal::cursor_mut) {
                cursor.discard_past();
            }
        }
        Ok(count)
    }

    fn materialize_cursor(&mut self, name: &str, motion: Option<parser::CursorMotion>, delivery: Delivery<'_>) -> error::Result<()> {
        let probe = self.cancellation_probe();
        let active_workers = self.instance.active_workers.clone();
        let control = self.read_control(&probe, &active_workers).with_sort_target(self.sort_target());
        let checks = std::cell::RefCell::default();
        let changes = self.resume_cursor(name, &self.read_access()?, control, Some(&checks), motion, delivery)?;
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
            self.materialize_cursor(&name, None, Delivery::Retain)?;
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
        if node.requires_cte_materialization() && Self::cursor_definitions(query) {
            return self.declare_with_inputs(query, scroll, None);
        }
        let mut columns = Vec::new();
        let mut rows = Vec::new();
        let mut eager_casts = None;
        // Validate the declaration with the same rules regardless of
        // whether its work table can be suspended.
        let described = if !locking && node.requires_cte_materialization() {
            let mut casts = super::record::RecordCasts::default();
            self.describe_writable_query(query, super::Parameters::Simple, 0, &mut Vec::new(), &mut casts)?;
            Some(casts)
        } else { None };
        // A single recursive reader can have a resumable work table in
        // the physical plan. Keep shared CTEs and command groups on their
        // statement-wide materialization path. Planning never runs the seed.
        let clause = node.with_clause();
        let recursive = if described.is_some() && clause.is_recursive()
            && clause.definitions().len() == 1
            && !super::write::commands::has_commands(query)
        {
            self.with_read_access(
                |access, _| {
                    let resolver = access.resolver()?;
                    let plan = crate::select::analyze_select(
                        resolver, b"", query, crate::select::SelectPurpose::RecursiveCursor, || Ok(access),
                    ).and_then(|query| query.plan(resolver));
                    let plan = match plan {
                        Ok(plan) => plan,
                        Err(error) => match error.downcast::<Diagnostic>() {
                            Ok(report) if matches!(report.state,
                                SqlState::FEATURE_NOT_SUPPORTED | SqlState::INVALID_RECURSION
                            ) => return Ok(None),
                            Ok(report) => return Err(report.into()),
                            Err(error) => return Err(error),
                        },
                    };
                    Ok(Some(plan).filter(|plan| {
                        let mut root = plan.root();
                        loop {
                            if matches!(root.kind, OperatorKind::Recursive { .. }) { break true; }
                            let Some(input) = root.unary_input() else { break false };
                            root = input;
                        }
                    }))
                },
                |_, access, plan| Ok(plan.map(|plan| Box::new(PendingRead {
                    plan, arguments: Vec::new(), bindings: access.bindings.take(), snapshot: access.snapshot.clone(),
                }))),
            )?
        } else { None };
        let pending = if let Some(read) = recursive {
            columns.extend_from_slice(read.plan.columns());
            Some(read)
        } else if described.is_some() {
            eager_casts = described;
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
            None
        } else {
            let (read, locks) = self.with_read_access(
                |access, _| super::compile_read(access, query, super::Parameters::Simple),
                |_, access, mut plan| {
                    let locks = LockScan::bind(&mut plan, access, locking)?;
                    let pending = PendingRead {
                        plan, arguments: Vec::new(), bindings: access.bindings.take(), snapshot: access.snapshot.clone(),
                    };
                    Ok((Box::new(pending), locks))
                },
            )?;
            lock_scan = locks;
            columns.extend_from_slice(read.plan.columns());
            Some(read)
        };
        let mut cursor = Self::ready_cursor(
            &self.read_access()?,
            node,
            scroll,
            tracked,
            pending,
            columns,
            rows,
        )?;
        if let Some(casts) = eager_casts { cursor.casts = casts; }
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

    fn ready_cursor(
        access: &super::Access<'_>,
        node: &Node,
        scroll: Option<bool>,
        tracked: Option<HeapScan>,
        pending: Option<Box<PendingRead>>,
        mut columns: Vec<crate::SelectColumn>,
        rows: Vec<Vec<ScalarValue>>,
    ) -> error::Result<Cursor> {
        let relations = pending.iter().flat_map(|r| r.bindings.iter().map(|b| b.table.oid())).collect();
        // The last slot stays in the snapshot for MOVE and repeated writes.
        // FETCH and hold promotion remove it from client-visible rows.
        let position_source = tracked.map(|scan| {
            columns.pop();
            if matches!(scan.origin, HeapOrigin::Family(_)) { columns.pop(); }
            (scan.relation, scan.origin)
        });
        let scroll = scroll.unwrap_or_else(|| !node.contains_query_lock() && node.as_query().is_some_and(|q|
            q.order().len() != 0 || matches!(q.sources(), [source] if source.as_named_query_table().is_some())));
        let resolver = access.resolver()?;
        let layouts = sql_spi::RecordLayouts::capture(
            columns.iter().map(|c| &c.descriptor.sql_type),
            |oid| Ok(resolver.composite_slots(oid)?),
        )?;
        let casts = pending.as_ref().map(|read| super::record::RecordCasts::capture(resolver, &read.plan, true))
            .transpose()?.unwrap_or_default();
        Ok(Cursor {
            layouts,
            casts,
            retention: Retention::Transaction,
            relations,
            pending,
            active: None,
            definitions: None,
            batches: None,
            columns,
            rows,
            at: 0,
            scroll,
            binary: false,
            lock_scan: None,
            position_source,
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
            let columns = plan.columns().to_vec();
            let read = PendingRead {
                plan,
                arguments: arguments.to_vec(),
                bindings: view.bindings.take(),
                snapshot: view.snapshot.clone(),
            };
            let mut cursor = Self::ready_cursor(
                access,
                node,
                command.cursor_scroll(),
                tracked,
                Some(Box::new(read)),
                columns,
                Vec::new(),
            )?;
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
        move_only: bool,
        access: &super::Access<'_>,
        control: executor::ExecContext<'_>,
        checks: Option<&std::cell::RefCell<crate::rows::DeferredChecks>>,
    ) -> error::Result<(Vec<crate::SelectColumn>, Option<Vec<ScalarValue>>, u64)> {
        if self.activity.cursors.borrow().cursor_id(name) != Some(id) {
            return Err(missing(name));
        }
        self.resume_cursor(name, access, control, checks, Some(motion), Delivery::buffered(move_only))?;
        let mut portals = self.activity.cursors.borrow_mut();
        let span = portals.advance(name, motion, move_only)?;
        if move_only { return Ok((Vec::new(), None, span.len() as u64)); }
        let cursor = portals
            .entries
            .get(name)
            .and_then(Portal::cursor)
            .ok_or_else(|| missing(name))?;
        let value = if span.is_empty() {
            None
        } else {
            cursor.validate_records(access, retain_layout)?;
            Some(cursor.projected(span.start)?.retain()?)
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
                if let Some(changed) = self.resume_cursor(name, access, control, checks, Some(motion), Delivery::buffered(command.move_only()))? {
                    *settings = Some(changed);
                }
            }
            let rows = self.activity.cursors.borrow_mut().advance(name, motion, command.move_only())?;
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
        self.resume_cursor(name, access, control, checks, None, Delivery::Retain)
    }

    fn resume_cursor(
        &self, name: &str, access: &super::Access<'_>, control: executor::ExecContext<'_>,
        checks: Option<&std::cell::RefCell<crate::rows::DeferredChecks>>,
        motion: Option<parser::CursorMotion>, mut delivery: Delivery<'_>,
    ) -> error::Result<Option<Box<variables::SessionSettings>>> {
        let mut cursor = {
            let mut portals = self.activity.cursors.borrow_mut();
            let portal = portals.entries.get_mut(name).ok_or_else(|| missing(name))?;
            match &portal.state {
                State::Ready(cursor) if (cursor.pending.is_none() && cursor.active.is_none())
                    || cursor.target(motion) <= cursor.len() => return Ok(None),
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
            let target = cursor.target(motion);
            let acquire = |target, key: &[u8], mode, wait| {
                let owner = access.owner.ok_or_else(sql_error::invalid_row)?;
                self.lock_cursor_row(owner, target, key, mode, wait)
            };
            let statement = cursor.lock_scan.as_ref().map(|scan| crate::rows::StatementScope::Cursor {
                current: &access.snapshot, start: scan.start, acquire: &acquire,
            }).or(access.statement);
            let changes = super::AttemptSettings::default();
            let settings = access.statement_settings.or_else(|| cursor.definitions.as_ref().map(|_| &changes));
            let mut read = match cursor.active.take() {
                Some(read) => read,
                None => {
                    let pending = cursor.pending.take().ok_or_else(sql_error::invalid_row)?;
                    let execution = Execution::start_retained(pending.plan.into_physical(), pending.arguments,
                        &access.memory.for_execution(control));
                    cursor.batches = Some(batches::Batches::new(execution.layout().clone(), access.memory.for_execution(control)));
                    Box::new(ActiveRead {
                        guests: Default::default(),
                        execution,
                        bindings: pending.bindings,
                        snapshot: pending.snapshot,
                    })
                }
            };
            let streaming = matches!(delivery, Delivery::Stream(_));
            read.execution.begin_motion(streaming);
            if streaming { cursor.validate_records(access, false)?; }
            let batches = cursor.batches.as_mut().ok_or_else(sql_error::invalid_row)?;
            // A seek needs only its destination, a streaming FETCH needs
            // the final position for CURRENT OF, and a buffered FETCH
            // needs the whole span until its caller has consumed it.
            let discard = !cursor.scroll && cursor.retention == Retention::Transaction;
            // A negative absolute offset is measured from the unknown
            // end. Keep its rolling suffix until the producer is exhausted.
            let buffered = matches!(delivery, Delivery::Retain);
            let first = |end: usize| match motion {
                Some(parser::CursorMotion::Absolute(n)) if n < 0 => end.saturating_sub(n.unsigned_abs() as usize),
                Some(parser::CursorMotion::Relative(_) | parser::CursorMotion::Absolute(_)) => target.saturating_sub(1),
                _ if !buffered => target.saturating_sub(1),
                _ => cursor.at,
            };
            if discard { batches.discard_before(first(batches.len())); }
            let load = |slot| {
                let mut scope = access.with_common(&[]);
                scope.snapshot = read.snapshot.clone();
                scope.statement = statement;
                scope.statement_settings = settings;
                cursor.definitions.as_ref().ok_or_else(sql_error::invalid_row)?
                    .load(slot, self, &scope, control, checks)
            };
            let mut view = access.with_common(&[]);
            if cursor.definitions.is_some() { view.load_common = Some(&load); }
            view.statement = statement;
            view.statement_settings = settings;
            view.snapshot = read.snapshot.clone();
            view.bindings.replace(std::mem::take(&mut read.bindings));
            let mut functions = super::functions::Calls::new(self, &view);
            if let Some(checks) = checks { functions = functions.with_checks(checks); }
            let suspended = functions.resume(&mut read.guests, |eval| {
                while let Some(left) = std::num::NonZeroUsize::new(target.saturating_sub(batches.len())) {
                    let mut chunk = column_batch::DataChunk::default();
                    if !read.execution.next(&view, control, eval, left.min(super::OUTPUT_BATCH_ROWS), &mut chunk)? {
                        return Ok(false);
                    }
                    if let Delivery::Stream(emit) = &mut delivery {
                        functions.deliver(&cursor.columns, read.execution.layout(), &chunk, cursor.binary, *emit)?;
                        let positioned = cursor.lock_scan.as_ref().is_some_and(|scan| !scan.targets.is_empty())
                            || cursor.position_source.is_some();
                        if !positioned || chunk.logical_len() < left.get() {
                            batches.consumed(chunk.logical_len())?;
                            continue;
                        }
                    }
                    let end = batches.len().saturating_add(chunk.logical_len());
                    if discard && end <= first(end) {
                        batches.consumed(chunk.logical_len())?;
                        continue;
                    }
                    read.execution.prepare_retention(control, &mut chunk)?;
                    batches.append(chunk)?;
                    if discard { batches.discard_before(first(batches.len())); }
                }
                Ok(true)
            })?;
            let private = functions.changes();
            if suspended {
                read.execution.suspend();
                read.bindings = view.bindings.take();
                cursor.active = Some(read);
            }
            if !suspended { cursor.definitions = None; }
            Ok(changes.into_inner().or(private))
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
        let access = self.read_access()?;
        let table = access.positioned_table((&target).into())?;
        // A forward-only, non-updatable cursor can already have released this row.
        // Validate the target first, then resolve its retained position.
        let row = || {
            let index = cursor.at.checked_sub(1).filter(|i| *i < cursor.len()).ok_or_else(|| {
                Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                    format!(r#"cursor "{name}" is not positioned on a row"#))
            })?;
            cursor.at_row(index)
        };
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
            let row = row()?;
            let keys = target.slots.clone().map(|slot| row.value(slot)).collect::<error::Result<Vec<_>>>()?;
            let (base, key) = target.binding.lock_key(&keys)?;
            if access.snapshot.deleted_since(base.tablet, &key, scan.start)? {
                return node.missing_current_row().map(Some).ok_or_else(sql_error::unsupported);
            }
            let (source, keys) = if table.has_descendants() || table.is_partitioned() {
                let (oid, rest) = keys.split_first().ok_or_else(unsupported)?;
                let id = oid.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(unsupported)?;
                (Some(u32::try_from(id)?), rest)
            } else { (None, keys.as_slice()) };
            let [value] = keys else { return Err(unsupported().into()) };
            let column = if table.has_rowid() {
                catalog::ROWID_NAME
            } else if source.is_none() && table.codec().compact_primary() {
                std::str::from_utf8(&table.codec().columns()[table.codec().primary_slot()].name)?
            } else { return Err(unsupported().into()) };
            if target.recheck {
                let owner = access.owner.ok_or_else(sql_error::invalid_row)?;
                self.lock_cursor_row(owner, base, &key, target.mode, true)?;
                target.snapshot.validate_locked_row(base.tablet, &key)?;
            }
            (column, value.clone(), source)
        } else {
            let (_, origin) = cursor.position_source.as_ref().filter(|(oid, _)| *oid == table.oid())
                .ok_or_else(unsupported)?;
            let row = row()?;
            let source = match origin {
                HeapOrigin::Single => None,
                HeapOrigin::Family(leaves) => {
                    let slot = row.len().checked_sub(2).ok_or_else(sql_error::invalid_row)?;
                    let oid = row.value(slot)?.as_i64().ok().flatten().and_then(|id| u32::try_from(id).ok());
                    Some(oid.filter(|oid| leaves.contains(oid)).ok_or_else(sql_error::invalid_row)?)
                }
            };
            let slot = row.len().checked_sub(1).ok_or_else(sql_error::invalid_row)?;
            (catalog::ROWID_NAME, row.value(slot)?, source)
        };
        let id = value.as_i64().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)?;
        node.positioned_write_on(column, id, source).map(Some).ok_or_else(sql_error::unsupported)
    }
}
