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
use catalog::{Relation, TriggerEvent};
use executor::{ScanBounds, StatementWriter};
use sql_types::RowLayout;
use values::{Row, ScalarValue};

pub(crate) struct Writer<'a> {
    pub details: crate::diagnostic::RowDetails,
    pub date_style: sql_types::postgres::DateStyle,
    pub sequences: &'a std::cell::RefCell<catalog::SequenceSession>,
    pub notice: &'a dyn Fn(String),
    pub rows: row_store::RowWriter<'a, engine::StatementWrites<'a>>,
    pub engine: &'a engine::StorageEngine,
    pub tx: &'a engine::Transaction,
    pub(crate) references: super::references::References,
    pub snapshot: &'a engine::Snapshot,
    pub(crate) resolver: catalog::Resolver<'a, 'a>,
    pub(crate) authorized_functions: std::collections::BTreeSet<catalog::Oid>,
    pub(crate) triggers: super::Triggers<'a>,
    pub(crate) row_actions: Vec<RowInsert<'a>>,
}

pub(crate) struct RowInsert<'a> {
    pub slots: Vec<(usize, usize)>,
    pub target: Relation,
    pub writer: Writer<'a>,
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
            triggers: self.triggers.nested(),
            row_actions: Vec::new(),
            snapshot: self.snapshot,
            resolver: self.resolver,
            authorized_functions: Default::default(),
        }
    }

    pub(crate) fn insert_checked(&mut self, storage: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        self.references.record(None, Some(&storage.parent_values(row)?))?;
        self.rows.insert(storage.leaf()?, row)
            .map_err(|error| crate::diagnostic::write_failure(&self.details, self.date_style, error, storage, row))
    }

    pub(crate) fn normalize<'a>(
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

/// One execution of a write plan. Nested rules, COPY and referential
/// actions must never inherit checks from the caller's view chain.
pub(crate) struct StatementRows<'w, 'a> {
    pub(crate) current_row: Option<&'w ScalarValue>,
    writer: &'w mut Writer<'a>,
    output: Option<crate::write::RowOutput<'w>>,
    view: Option<(&'w [crate::write::ViewCheck], scalar::EvalContext<'w>)>,
}

impl<'a> Writer<'a> {
    pub(crate) fn statement<'w>(
        &'w mut self,
        checks: &'w [crate::write::ViewCheck],
        eval: scalar::EvalContext<'w>,
        output: Option<crate::write::RowOutput<'w>>,
    ) -> StatementRows<'w, 'a> {
        StatementRows { writer: self, current_row: None, output, view: (!checks.is_empty()).then_some((checks, eval)) }
    }

    pub(crate) fn direct(&mut self) -> StatementRows<'_, 'a> {
        StatementRows { writer: self, current_row: None, output: None, view: None }
    }
}

impl StatementRows<'_, '_> {
    fn returning(&mut self, row: &[ScalarValue]) -> error::Result<()> {
        if let Some(output) = &mut self.output {
            output.project(row)?;
        }
        Ok(())
    }

    fn check_view(&self, leaf: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        let Some((checks, context)) = self.view else { return Ok(()) };
        let parent = leaf.parent_values(row)?;
        for check in checks {
            if !check.accepts(&parent, context)? {
                let mut error = sql_error::Diagnostic::error(
                    sql_error::SqlState::WITH_CHECK_OPTION_VIOLATION,
                    format!(r#"new row violates check option for view "{}""#, check.name),
                );
                error.detail = crate::diagnostic::failing_row(
                    &self.writer.details, self.writer.date_style, leaf, row,
                );
                return Err(error.into());
            }
        }
        Ok(())
    }
}

impl StatementWriter for StatementRows<'_, '_> {
    type Storage = Relation;
    const MAX_ROW_BYTES: usize = engine::MAX_ROW_BYTES;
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
        Ok(ScalarValue::bigint(self.writer.sequences.borrow_mut().next(sequence, &self.writer.engine.catalog_transaction(self.writer.tx))?))
    }

    fn visit(
        &mut self,
        storage: &Relation,
        selection: ScanBounds,
        mut consume: impl FnMut(Self::Row<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        for leaf in storage.leaves() {
            let read = self.writer
                .engine
                .read(leaf.leaf()?.base.tablet, self.writer.snapshot, None)?;
            let mut rows = scan(storage, leaf, &read, selection)?;
            while let Some(row) = rows.advance()? {
                if self.current_row.is_some_and(|key| row.values().get(storage.codec().primary_slot()) != Some(key)) {
                    continue;
                }
                consume(row)?;
            }
        }
        Ok(())
    }

    fn insert(&mut self, root: &Relation, row: &[ScalarValue]) -> error::Result<bool> {
        let leaf = if root.is_partitioned() {
            root.route(row).map_err(|e| crate::diagnostic::check_failure(
                &self.writer.details, self.writer.date_style, e, root, row))?
        } else {
            root
        };
        self.insert_leaf(root, leaf, row, None)
    }

    fn delete(&mut self, root: &Relation, row: &[ScalarValue]) -> error::Result<bool> {
        let leaf = root.route(row)?;
        if !self.delete_leaf(root, leaf, &leaf.leaf_values(row)?)? {
            return Ok(false);
        }
        self.writer.references.record(Some(row), None)?;
        self.returning(row)?;
        Ok(true)
    }

    fn update(
        &mut self,
        storage: &Relation,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
    ) -> error::Result<bool> {
        let old = before;
        let source = storage.route(old)?;
        let original = source.leaf_values(old)?;
        let before = original.as_ref();
        let values = source.leaf_values(after)?;
        let Some(proposed) = self.writer.triggers.before(storage, source, TriggerEvent::Update, Some(before), &values)? else {
            return Ok(false);
        };
        let tuple = source.parent_values(&proposed)?;
        let dest = storage.route(&tuple)
            .map_err(|e| crate::diagnostic::check_failure(&self.writer.details, self.writer.date_style, e, storage, &tuple))?;
        if source.oid() != dest.oid() {
            if !self.delete_leaf(storage, source, before)? {
                return Ok(false);
            }
            return self.insert_leaf(storage, dest, &tuple, Some(old));
        }
        let mut ids = source.leaf_ids(assigned)?;
        if matches!(proposed, std::borrow::Cow::Owned(_)) {
            for (slot, column) in source.codec().columns().iter().enumerate() {
                if proposed[slot] != values[slot] && !ids.contains(&column.id) {
                    ids.to_mut().push(column.id);
                }
            }
        }
        for (slot, _) in dest.generated_columns() {
            let id = dest.codec().columns()[*slot].id;
            if !ids.contains(&id) {
                ids.to_mut().push(id);
            }
        }
        let assigned = ids.as_ref();
        let normalized = self.writer.normalize(&proposed, dest, Some(assigned))?;
        let after = normalized.as_ref();
        dest.check_row(after, self.writer.notice)
            .map_err(|e| crate::diagnostic::check_failure(&self.writer.details, self.writer.date_style, e, dest, after))?;
        let tuple = dest.parent_values(after)?;
        self.writer.references.record(Some(old), Some(&tuple))?;
        // A committed locator can still be targeted by a concurrent writer.
        // Only private heap tuples can move without a forwarding chain.
        let heap = source.codec().columns()[source.codec().primary_slot()].visibility
            == catalog_types::ColumnVisibility::Hidden;
        let private_heap = heap && (source.is_temporary() || self.writer.snapshot.is_own_insert(
            source.leaf()?.base.tablet, &row_store::row_key(source.codec(), before)?,
        )?);
        if private_heap
            || before[source.codec().primary_slot()] != after[dest.codec().primary_slot()]
        {
            self.writer.rows.delete(source.leaf()?, before)?;
            self.writer.rows.insert(dest.leaf()?, after)
                .map_err(|e| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, e, dest, after))?;
        } else {
            self.writer.rows.update(source.leaf()?, before, after, assigned)
                .map_err(|error| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, error, source, after))?;
        }
        self.check_view(dest, after)?;
        self.writer.triggers.capture(source, TriggerEvent::Update, Some(before), Some(after))?;
        self.update_actions(&tuple)?;
        self.returning(&tuple)?;
        Ok(true)
    }
}

impl StatementRows<'_, '_> {
    fn insert_leaf(&mut self, root: &Relation, leaf: &Relation, row: &[ScalarValue], moved: Option<&[ScalarValue]>) -> error::Result<bool> {
        let values = leaf.leaf_values(row)?;
        let Some(proposed) = self.writer.triggers.before(root, leaf, TriggerEvent::Insert, None, &values)? else {
            if moved.is_some() {
                self.writer.references.record(moved, None)?;
            }
            return Ok(false);
        };
        let normalized = self.writer.normalize(&proposed, leaf, None)?;
        let row = normalized.as_ref();
        let tuple = leaf.parent_values(row)?;
        if (matches!(proposed, std::borrow::Cow::Owned(_)) || !root.is_partitioned())
            && !super::triggers::belongs_to(root, leaf, row)? {
            return Err(crate::diagnostic::check_failure(&self.writer.details, self.writer.date_style,
                catalog::Error::PartitionViolation.into(), leaf, row));
        }
        leaf.check_row(row, self.writer.notice)
            .map_err(|e| crate::diagnostic::check_failure(&self.writer.details, self.writer.date_style, e, leaf, row))?;
        self.writer.references.record(moved, Some(&tuple))?;
        self.writer.rows.insert(leaf.leaf()?, row)
            .map_err(|error| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, error, leaf, row))?;
        self.check_view(leaf, row)?;
        self.writer.triggers.capture(leaf, TriggerEvent::Insert, None, Some(row))?;
        if moved.is_some() {
            self.update_actions(&tuple)?;
        }
        self.returning(&tuple)?;
        Ok(true)
    }

    fn delete_leaf(&mut self, root: &Relation, leaf: &Relation, row: &[ScalarValue]) -> error::Result<bool> {
        if self.writer.triggers.before(root, leaf, TriggerEvent::Delete, Some(row), row)?.is_none() {
            return Ok(false);
        }
        self.writer.rows.delete(leaf.leaf()?, row)
            .map_err(|e| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, e, leaf, row))?;
        self.writer.triggers.capture(leaf, TriggerEvent::Delete, Some(row), None)?;
        Ok(true)
    }

    fn update_actions(&mut self, tuple: &[ScalarValue]) -> error::Result<()> {
        for action in &mut self.writer.row_actions {
            let mut row = vec![ScalarValue::NULL; action.target.codec().columns().len()];
            for &(src, dest) in &action.slots {
                row[dest] = tuple[src].clone();
            }
            action.writer.direct().insert(&action.target, &row)?;
        }
        Ok(())
    }
}
