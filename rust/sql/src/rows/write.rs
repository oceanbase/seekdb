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
    pub details: crate::diagnostic::RowDetails,
    pub date_style: sql_types::postgres::DateStyle,
    pub sequences: &'a std::cell::RefCell<catalog::SequenceSession>,
    pub notice: &'a dyn Fn(String),
    pub rows: row_store::RowWriter<engine::StatementWrites<'a>>,
    pub engine: &'a engine::StorageEngine,
    pub tx: &'a engine::Transaction,
    pub(crate) references: super::references::References,
    pub snapshot: &'a engine::Snapshot,
    pub(crate) resolver: catalog::Resolver<'a, 'a>,
    pub(crate) authorized_functions: std::collections::BTreeSet<catalog::Oid>,
    pub(crate) row_actions: Vec<RowInsert<'a>>,
    pub(crate) transitions: Vec<TransitionReport>,
}

pub(crate) struct RowInsert<'a> {
    pub before: bool,
    pub input: InsertInput,
    pub target: Relation,
    pub writer: Writer<'a>,
}

pub(crate) enum InsertInput {
    Record { old: bool, plan: crate::CompiledWrite<super::BindingId> },
    Projection(Vec<(usize, usize)>),
}

/// Project a transition row as soon as it is available. For a loop whose
/// only action is RAISE, the formatted output is all the AFTER trigger needs.
pub(crate) struct TransitionReport {
    format: scalar::FunctionNotice,
    pub messages: Vec<String>,
}

impl Writer<'_> {
    /// Nested writes share the storage statement, never the outer relation's
    /// actions, pending FK changes or transition rows.
    pub(crate) fn nested(&self) -> Self {
        Self {
            notice: self.notice,
            details: Default::default(),
            date_style: self.date_style,
            sequences: self.sequences,
            rows: self.rows,
            engine: self.engine,
            tx: self.tx,
            references: Default::default(),
            row_actions: Vec::new(),
            transitions: Vec::new(),
            snapshot: self.snapshot,
            resolver: self.resolver,
            authorized_functions: Default::default(),
        }
    }

    pub(crate) fn bind_transitions(
        &mut self,
        root: &Relation,
        storage: &Relation,
        event: catalog::TriggerEvent,
    ) -> error::Result<()> {
        let mut index = 0;
        for action in root.statement_triggers(event, false) {
            let catalog::TriggerProgram::TransitionLoop { fields, parts, .. } = &action.program else {
                continue;
            };
            let mut arguments = Vec::with_capacity(fields.len());
            for field in fields {
                let (slot, column) = storage.codec().columns().iter().enumerate().find(|(_, c)| {
                    c.visibility == catalog_types::ColumnVisibility::Visible && c.name == field.as_bytes()
                }).ok_or_else(|| catalog::Error::UnknownAttribute(field.clone(), root.name.clone()))?;
                let ty = column.column_type.sql_type.builtin().ok_or_else(sql_error::unsupported)?;
                arguments.push((slot, ty));
            }
            let format = scalar::FunctionNotice { arguments, parts: parts.clone() };
            if let Some(report) = self.transitions.get_mut(index) {
                report.format = format;
            } else {
                self.transitions.push(TransitionReport { format, messages: Vec::new() });
            }
            index += 1;
        }
        Ok(())
    }

    fn capture_old(&mut self, row: &[ScalarValue]) -> error::Result<()> {
        for report in &mut self.transitions {
            report.messages.push(report.format.render(row)?);
        }
        Ok(())
    }

    fn fire_update(
        &mut self,
        storage: &Relation,
        before: bool,
        old: &[ScalarValue],
        new: &[ScalarValue],
    ) -> error::Result<()> {
        for action in self.row_actions.iter_mut().filter(|a| a.before == before) {
            let (row, plan) = match &action.input {
                InsertInput::Projection(slots) => {
                    let mut row = vec![ScalarValue::NULL; action.target.codec().columns().len()];
                    for &(src, dest) in slots {
                        row[dest] = new[src].clone();
                    }
                    action.writer.insert(&action.target, &row)?;
                    continue;
                }
                InsertInput::Record { old: prior, plan } => (if *prior { old } else { new }, plan),
            };
            let mut fields = Vec::new();
            let mut types = Vec::new();
            for (value,column) in row.iter().zip(storage.codec().columns()) {
                if column.visibility == catalog_types::ColumnVisibility::Visible {
                    types.push(column.column_type.sql_type.clone());
                    fields.push(value.clone());
                }
            }
            let value = scalar::record::construct(fields, &types)?;
            plan.execute(&mut action.writer, &action.target, &[value], Default::default(), Default::default())?;
        }
        Ok(())
    }

    fn normalize<'a>(
        &mut self,
        values: &'a [ScalarValue],
        storage: &Relation,
        assigned: Option<&[u64]>,
    ) -> error::Result<std::borrow::Cow<'a, [ScalarValue]>> {
        // Check only the leaf receiving this row. A read or DELETE does not
        // evaluate a stored generation expression or a CHECK constraint.
        for oid in storage.write_functions() {
            if self.authorized_functions.insert(oid) {
                self.resolver.require_execute(oid)?;
            }
        }
        let mut row = std::borrow::Cow::Borrowed(values);
        for (slot, types) in storage.record_fields() {
            if assigned.is_some_and(|ids| !ids.contains(&storage.codec().columns()[*slot].id)) {
                continue;
            }
            row.to_mut()[*slot] = scalar::record::normalize(&values[*slot], types)?;
        }
        for (slot, program) in storage.generated_columns() {
            let value = program.evaluate(&row)?;
            row.to_mut()[*slot] = value;
            if row[*slot].is_null() && !storage.codec().columns()[*slot].column_type.nullable {
                return Err(crate::diagnostic::write_failure(
                    &self.details, self.date_style,
                    row_store::Error::NotNull { slot: *slot }, storage, &row,
                ));
            }
        }
        Ok(row)
    }
}

impl StatementWriter for Writer<'_> {
    type Storage = Relation;
    type Row<'row> = Row;
    type Error = error::Error;
    fn layout(storage: &Relation) -> &RowLayout {
        storage.codec().layout()
    }

    fn column_id(storage: &Relation, slot: usize) -> u64 {
        storage.codec().columns()[slot].id
    }

    fn next_value(&self, storage: &Relation, slot: usize) -> error::Result<ScalarValue> {
        let (_, sequence) = storage.identity_sequence(slot).ok_or(catalog::Error::InvalidCatalog)?;
        Ok(ScalarValue::bigint(self.sequences.borrow_mut().next(sequence, &self.engine.catalog_transaction(self.tx))?))
    }

    fn visit(
        &mut self,
        storage: &Relation,
        selection: ScanBounds,
        mut consume: impl FnMut(Self::Row<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        for leaf in storage.leaves() {
            let read = self
                .engine
                .read(leaf.leaf()?.base.tablet, self.snapshot, None)?;
            let mut rows = scan(storage, leaf, &read, selection)?;
            while let Some(row) = rows.advance()? {
                consume(row)?;
            }
        }
        Ok(())
    }

    fn insert(&mut self, storage: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        let storage = storage.route(row)
            .map_err(|e| crate::diagnostic::check_failure(&self.details, self.date_style, e, storage, row))?;
        let values = storage.leaf_values(row)?;
        let normalized = self.normalize(&values, storage, None)?;
        let row = normalized.as_ref();
        storage.check_row(row, self.notice)
            .map_err(|e| crate::diagnostic::check_failure(&self.details, self.date_style, e, storage, row))?;
        self.references.record(None, Some(&storage.parent_values(row)?))?;
        self.rows
            .insert(storage.leaf()?, row)
            .map_err(|error| crate::diagnostic::write_failure(&self.details, self.date_style, error, storage, row))
    }

    fn delete(&mut self, storage: &Relation, row: &[ScalarValue]) -> error::Result<bool> {
        // The supported row program returns NEW. It is NULL for DELETE,
        // so a BEFORE program cancels the deletion and its RI actions.
        if storage.row_triggers(catalog::TriggerEvent::Delete).any(|t| t.before()) {
            return Ok(false);
        }
        self.capture_old(row)?;
        let storage = storage.route(row)?;
        let values = storage.leaf_values(row)?;
        self.references.record(Some(row), None)?;
        self.rows
            .delete(storage.leaf()?, &values)
            .map(|_| true)
            .map_err(|e| crate::diagnostic::write_failure(&self.details, self.date_style, e, storage, &values))
    }

    fn update(
        &mut self,
        storage: &Relation,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
    ) -> error::Result<()> {
        self.fire_update(storage, true, before, after)?;
        let old = before;
        let source = storage.route(before)?;
        let dest = storage.route(after)
            .map_err(|e| crate::diagnostic::check_failure(&self.details, self.date_style, e, storage, after))?;
        let original = source.leaf_values(before)?;
        let before = original.as_ref();
        let values = dest.leaf_values(after)?;
        let mut ids = dest.leaf_ids(assigned)?;
        for (slot, _) in dest.generated_columns() {
            let id = dest.codec().columns()[*slot].id;
            if !ids.contains(&id) {
                ids.to_mut().push(id);
            }
        }
        let assigned = ids.as_ref();
        let normalized = self.normalize(&values, dest, Some(assigned))?;
        let after = normalized.as_ref();
        dest.check_row(after, self.notice)
            .map_err(|e| crate::diagnostic::check_failure(&self.details, self.date_style, e, dest, after))?;
        self.references.record(Some(old), Some(&dest.parent_values(after)?))?;
        // The destination key is final only after stored columns have been
        // generated. A new leaf allocates its own hidden locator on insert.
        // Temporary heaps have no concurrent readers in other sessions.
        // Append the new tuple and retire its old locator on UPDATE.
        let temporary_heap = source.is_temporary()
            && source.codec().columns()[source.codec().primary_slot()].visibility
                == catalog_types::ColumnVisibility::Hidden;
        if temporary_heap || source.oid() != dest.oid()
            || before[source.codec().primary_slot()] != after[dest.codec().primary_slot()]
        {
            self.rows.delete(source.leaf()?, before)?;
            self.rows.insert(dest.leaf()?, after)
                .map_err(|e| crate::diagnostic::write_failure(&self.details, self.date_style, e, dest, after))?;
        } else {
            self.rows.update(source.leaf()?, before, after, assigned)
                .map_err(|error| crate::diagnostic::write_failure(&self.details, self.date_style, error, source, after))?;
        }
        self.capture_old(old)?;
        if self.row_actions.iter().any(|action| !action.before) {
            let new = dest.parent_values(after)?;
            self.fire_update(storage, false, old, &new)?;
        }
        Ok(())
    }
}
