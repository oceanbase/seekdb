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

use super::references::WrittenRow;
use super::scan::scan;
use catalog::Relation;
use executor::{ScanBounds, StatementWriter};
use sql_types::RowLayout;
use values::{Row, ScalarValue};

use crate::session::trigger::{Modification, RowEvent, Target};

pub(crate) struct Writer<'a> {
    pub(crate) nested_command: u64,
    pub(crate) with_start: Option<engine::WritePosition>,
    pub(crate) can_rebind: bool,
    pub details: crate::diagnostic::RowDetails,
    pub(crate) session: &'a crate::Session,
    pub(crate) trigger_checks: super::DeferredChecks,
    pub date_style: sql_types::postgres::DateStyle,
    pub sequences: &'a std::cell::RefCell<catalog::SequenceSession>,
    pub notice: &'a dyn Fn(String),
    pub rows: row_store::RowWriter<'a, engine::StatementWrites<'a>>,
    pub engine: &'a engine::DatabaseStore,
    pub tx: &'a engine::Transaction,
    pub statement: &'a engine::Statement,
    pub(crate) references: super::references::References,
    pub snapshot: &'a engine::Snapshot,
    pub(crate) resolver: catalog::Resolver<'a, 'a>,
    pub(crate) authorized_functions: std::collections::BTreeSet<catalog::Oid>,
    pub(crate) after_rows: Vec<RowEvent>,
    pub(crate) update_rule: Option<KeyUpdate>,
    pub(crate) statement_filter: Option<StatementFilter>,
    pub(crate) suppress: Vec<(bool, std::sync::Arc<physical_expr::PhysicalExpr>)>,
    pub(crate) transitions: crate::session::trigger::TransitionTables,
    pub(crate) merge: bool,
    pub(crate) return_images: bool,
    pub(crate) return_old_xmin: bool,
    pub(crate) return_xids: bool,
    pub(crate) returned: Option<Vec<ReturnedRow>>,
}

/// Preserve the actual relation after partition routing. The value image
/// itself is already mapped back into the named target's column order.
pub(crate) struct ReturnedRow {
    pub row: Row,
    pub event: catalog::TriggerEvent,
    pub old_xmin: Option<u32>,
    pub old_table: catalog::Oid,
    pub table: catalog::Oid,
}

pub(crate) struct KeyUpdate {
    pub returns_row: bool,
    pub key: usize,
    pub fields: Vec<(usize, std::sync::Arc<physical_expr::PhysicalExpr>)>,
}

pub(crate) struct StatementFilter {
    pub old: bool,
    pub expr: Option<std::sync::Arc<physical_expr::PhysicalExpr>>,
    pub instead: bool,
    pub matched: usize,
}

impl Writer<'_> {
    fn filter_statement(&mut self, old: &[ScalarValue], new: &[ScalarValue]) -> error::Result<bool> {
        let Some(filter) = self.statement_filter.as_mut() else { return Ok(false) };
        let image = if filter.old { old } else { new };
        if let Some(expr) = &filter.expr {
            if self.session.evaluate_rule(self.tx, expr, image)? != ScalarValue::boolean(true) {
                return Ok(false);
            }
        }
        filter.matched += 1;
        Ok(filter.instead)
    }

    pub(super) fn identity_value(&self, storage: &Relation, slot: usize) -> error::Result<ScalarValue> {
        let (_, sequence) = storage.identity_sequence(slot).ok_or(catalog::Error::InvalidCatalog)?;
        Ok(ScalarValue::bigint(self.sequences.borrow_mut().next(sequence, &self.engine.catalog_transaction(self.tx))?))
    }

    fn route<'r>(&self, table: &'r Relation, row: &[ScalarValue]) -> error::Result<&'r Relation> {
        table.route(row).map_err(|e| {
            if let Some(catalog::Error::NoPartition { relation, key, values, .. }) = e.downcast_ref() {
                let mut report = sql_error::Diagnostic::error(sql_error::SqlState::CHECK_VIOLATION, e.to_string());
                if self.resolver.can_show_partition_key(*relation).unwrap_or(false) {
                    report.detail = Some(format!("Partition key of the failing row contains ({key}) = ({values})."));
                }
                return report.into();
            }
            crate::diagnostic::check_failure(&self.details, self.date_style, e, table, row)
        })
    }

    // BEFORE INSERT runs before conflict arbitration. Its result is also
    // the EXCLUDED image for DO UPDATE.
    pub(crate) fn before_insert<'a>(
        &mut self, table: &Relation, row: &'a [ScalarValue],
    ) -> error::Result<Option<std::borrow::Cow<'a, [ScalarValue]>>> {
        let leaf = if table.is_partitioned() {
            self.route(table, row)?
        } else { table };
        let candidate = self.before_row(table, leaf, None, Some(row), &[])?;
        // A leaf-local BEFORE trigger cannot redirect an INSERT. Check
        // the final tuple against the originally selected partition, even
        // if another child would accept it.
        if let Some(image) = candidate.as_deref().filter(|_| table.oid() != leaf.oid() && leaf.has_triggers()) {
            let moved = match table.route(image) {
                Ok(dest) => dest.oid() != leaf.oid(),
                Err(e) if matches!(e.downcast_ref::<catalog::Error>(),
                    Some(catalog::Error::NoPartition { .. } | catalog::Error::PartitionViolation)) => true,
                Err(e) => return Err(e),
            };
            if moved {
                return Err(crate::diagnostic::check_failure(&self.details, self.date_style,
                    catalog::Error::PartitionViolation.into(), leaf, &leaf.leaf_values(image)?));
            }
        }
        Ok(candidate)
    }

    /// OLD and NEW use the routed leaf's column order and type. Return
    /// the image to the caller in the query target's column order.
    fn before_row<'a>(
        &mut self, root: &Relation, leaf: &Relation, old: Option<&'a [ScalarValue]>,
        new: Option<&'a [ScalarValue]>, assigned: &[u64],
    ) -> error::Result<Option<std::borrow::Cow<'a, [ScalarValue]>>> {
        let input = new.or(old).ok_or_else(sql_error::invalid_row)?;
        if !leaf.has_triggers() {
            return Ok(Some(std::borrow::Cow::Borrowed(input)));
        }
        let insert_root = old.is_none().then_some(root);
        if root.oid() == leaf.oid() {
            return self.session.trigger_row(self.tx, Target::Table(leaf), insert_root, old, new,
                assigned, &mut self.trigger_checks);
        }
        let before = old.map(|row| leaf.leaf_values(row)).transpose()?;
        let after = new.map(|row| leaf.leaf_values(row)).transpose()?;
        let result = self.session.trigger_row(self.tx, Target::Table(leaf), insert_root,
            before.as_deref(), after.as_deref(), &leaf.leaf_ids(assigned)?, &mut self.trigger_checks)?;
        result.map(|row| Ok(std::borrow::Cow::Owned(leaf.parent_values(&row)?.into_owned()))).transpose()
    }

    /// A child returns its physical image. Project each target image to
    /// the named parent's shape, preserving the join input and tableoid.
    pub(crate) fn project_inherited_images(
        &mut self, root: &Relation, member: &Relation, first: usize,
    ) -> error::Result<()> {
        let Some(images) = &mut self.returned else { return Ok(()) };
        if images.len() == first { return Ok(()); }
        let slots = member.inherited_slots(root)?;
        let width = member.codec().columns().len();
        let count = if self.return_images { 3 } else { 1 };
        for image in &mut images[first..] {
            let values = image.row.values();
            let mut projected = Vec::with_capacity(slots.len() * count);
            for i in 0..count {
                for &slot in &slots {
                    projected.push(values.get(i * width + slot).ok_or_else(sql_error::invalid_row)?.clone());
                }
            }
            projected.extend_from_slice(values.get(count * width..).ok_or_else(sql_error::invalid_row)?);
            image.row = Row::from_values(projected);
        }
        Ok(())
    }

    // Writable CTEs share their input snapshot. A sibling can therefore
    // find the old version even after its physical tuple was retired.
    // Do not confuse a triggered change with a sibling command's write.
    fn modified_in_with(&self, leaf: &Relation, row: &[ScalarValue]) -> error::Result<bool> {
        let Some(start) = self.with_start else { return Ok(false) };
        if !self.same_command() || self.merge {
            return Ok(false);
        }
        let values = leaf.leaf_values(row)?;
        let key = row_store::row_key(leaf.codec(), &values)?;
        Ok(self.snapshot.changed_since(leaf.leaf()?.base.tablet, &key, start)?)
    }

    pub(crate) fn reserve_old_key(&self, table: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        self.lock_old(table, row, engine::RowLockMode::Update)
    }

    pub(crate) fn lock_old(&self, table: &Relation, row: &[ScalarValue], mode: engine::RowLockMode) -> error::Result<()> {
        let key = row_store::row_key(table.codec(), row)?;
        self.engine.lock_row(self.tx, self.statement, table.leaf()?.base, &key, mode, true)?;
        Ok(())
    }

    /// BEFORE may run SQL or suppress the change. Protect the input tuple
    /// before calling it, even if there will be no physical write.
    fn lock_before_trigger(
        &self,
        leaf: &Relation,
        old: &[ScalarValue],
        updated: Option<&[u64]>,
        snapshot: &engine::Snapshot,
    ) -> error::Result<()> {
        use catalog::{TriggerEvent, TriggerTiming};
        use engine::RowLockMode;
        let event = if updated.is_some() { TriggerEvent::Update } else { TriggerEvent::Delete };
        if !leaf.row_triggers(event).any(|t| t.timing() == TriggerTiming::Before) {
            return Ok(());
        }
        let mode = if let Some(assigned) = updated {
            let ids = leaf.leaf_ids(assigned)?;
            let writes = |slot: usize| ids.contains(&leaf.codec().columns()[slot].id);
            if leaf.codec().primary_slots().iter().copied().any(writes) || leaf.leaf()?.indexes.iter()
                .filter(|i| i.unique && i.predicate.is_none())
                .filter_map(|i| leaf.unique_key(i.tablet)?.1)
                .any(|slots| slots.iter().copied().any(writes))
            {
                RowLockMode::Update
            } else {
                RowLockMode::NoKeyUpdate
            }
        } else {
            RowLockMode::Update
        };
        let values = leaf.leaf_values(old)?;
        self.lock_old(leaf, &values, mode)?;
        // An earlier row's trigger may have changed this tuple. Do not
        // expose its stale OLD to a second user function, even if it skips.
        self.check_reentry_since(leaf, &values, Modification::BeforeTrigger, snapshot)
    }

    /// Share storage and the rollback boundary, but isolate per-target state.
    pub(crate) fn nested(&self) -> Self {
        Self {
            nested_command: self.nested_command,
            with_start: self.with_start,
            can_rebind: self.can_rebind,
            session: self.session,
            trigger_checks: Default::default(),
            notice: self.notice,
            details: Default::default(),
            date_style: self.date_style,
            sequences: self.sequences,
            rows: row_store::RowWriter::new(self.engine.statement_writes(self.tx, self.statement)),
            engine: self.engine,
            tx: self.tx,
            statement: self.statement,
            references: Default::default(),
            update_rule: None,
            statement_filter: None,
            suppress: Vec::new(),
            after_rows: Vec::new(),
            transitions: Default::default(),
            merge: false,
            returned: None, return_old_xmin: false, return_xids: false, return_images: false,
            snapshot: self.snapshot,
            resolver: self.resolver,
            authorized_functions: Default::default(),
        }
    }

    fn normalize<'a>(
        &mut self,
        mut row: std::borrow::Cow<'a, [ScalarValue]>,
        storage: &Relation,
        assigned: Option<&[u64]>,
        eval: Option<physical_expr::EvalContext<'_>>,
    ) -> error::Result<std::borrow::Cow<'a, [ScalarValue]>> {
        // Check only the leaf receiving this row. A read or DELETE does not
        // evaluate a stored generation expression or a CHECK constraint.
        for oid in storage.write_functions() {
            if self.authorized_functions.insert(oid) {
                self.resolver.require_execute(oid)?;
            }
        }
        for (slot, types) in storage.record_fields() {
            if assigned.is_some_and(|ids| !ids.contains(&storage.codec().columns()[*slot].id)) {
                continue;
            }
            let value = &row[*slot];
            let ty = &storage.codec().columns()[*slot].column_type.sql_type;
            let Some(bytes) = value.as_bytes().map_err(physical_expr::Error::from)? else {
                continue;
            };
            physical_expr::record::check_stored(bytes)?;
            let mut check = |oid, field: &ScalarValue| -> error::Result<()> {
                for check in self.resolver.domain_input_checks(oid)? {
                    let row = std::slice::from_ref(field);
                    if let Some(context) = eval {
                        check.verify_with_calls(
                            "",
                            row,
                            Some(self.notice),
                            &|function, args| {
                                Ok(context
                                    .functions
                                    .services
                                    .call(function, args)
                                    .map_err(physical_expr::Error::from)?)
                            },
                        )?;
                    } else {
                        check.verify("", row, Some(self.notice))?;
                    }
                }
                Ok(())
            };
            if let Some(change) = value.prior_layout() {
                let layouts = sql_spi::RecordLayouts::capture([ty], |oid| {
                    Ok(self.resolver.composite_slots(oid)?)
                })?;
                let current = layouts
                    .slots(change.record)
                    .and_then(|fields| fields.get(change.attribute.checked_sub(1)? as usize))
                    .and_then(Option::as_ref);
                if current.is_none_or(|(_, ty)| ty.oid() != change.current) {
                    return Err(sql_error::datum_version_mismatch());
                }
                check_record_domains(value, ty, &layouts, &mut check)?;
                row.to_mut()[*slot] = change.store(bytes);
            } else if ty.base_type().is_composite() {
                let value = physical_expr::record::normalize(value, types, check)?;
                row.to_mut()[*slot] = value;
            }
        }
        for (slot, program) in storage.generated_columns() {
            let value = program.evaluate(&row)?;
            row.to_mut()[*slot] = value;
            if row[*slot].is_null() && !storage.codec().columns()[*slot].column_type.nullable {
                return Err(crate::diagnostic::write_failure(
                    &self.details,
                    self.date_style,
                    row_store::Error::NotNull { slot: *slot },
                    storage,
                    &row,
                ));
            }
        }
        Ok(row)
    }

}

fn check_record_domains(
    value: &ScalarValue,
    ty: &sql_types::SqlType,
    layouts: &sql_spi::RecordLayouts,
    check: &mut dyn FnMut(catalog::Oid, &ScalarValue) -> error::Result<()>,
) -> error::Result<()> {
    if ty.is_domain() {
        check(ty.oid(), value)?;
    }
    let ty = ty.base_type();
    if value.is_null() {
        return Ok(());
    }
    if let Some(element) = ty.record_element() {
        let bytes = value
            .as_bytes()
            .map_err(physical_expr::Error::from)?
            .ok_or_else(sql_error::invalid_row)?;
        let array = sql_types::postgres::Array::parse(
            std::str::from_utf8(bytes)?,
            sql_types::Oid::TEXT_ARRAY,
        )
        .ok_or_else(sql_error::invalid_row)?;
        let element = sql_types::SqlType::composite(element).ok_or_else(sql_error::invalid_row)?;
        for item in array.elements.into_iter().flatten() {
            let value = ScalarValue::binary(item.into_bytes().into());
            check_record_domains(&value, &element, layouts, check)?;
        }
    } else if let Some(fields) = layouts.slots(ty.oid()) {
        let types: Vec<_> = fields.iter().flatten().map(|(_, ty)| ty.clone()).collect();
        let values = physical_expr::record::expand(value, types.clone())?;
        for (value, ty) in values.iter().zip(&types) {
            check_record_domains(value, ty, layouts, check)?;
        }
    }
    Ok(())
}

/// One execution of a write plan. Nested rules, COPY and referential
/// actions must never inherit checks from the caller's view chain.
pub(crate) struct StatementRows<'w, 'a> {
    pub(crate) terms: Option<&'w crate::write::WriteTerms>,
    pub(crate) probing_conflict: bool,
    pub(crate) source_leaf: Option<catalog::Oid>,
    pub(crate) delete_key: Option<crate::write::PrimaryKeyLookup>,
    pub(crate) delete_join: Option<(&'w crate::write::DeleteRuleJoin, executor::ExecContext<'w>)>,
    pub(crate) writer: &'w mut Writer<'a>,
    statement_checks: Option<(&'w [crate::write::ViewCheck], physical_expr::EvalContext<'w>)>,
}

impl<'a> Writer<'a> {
    pub(crate) fn statement<'w>(
        &'w mut self,
        checks: &'w [crate::write::ViewCheck],
        eval: physical_expr::EvalContext<'w>,
    ) -> StatementRows<'w, 'a> {
        StatementRows { writer: self, terms: None, probing_conflict: false, source_leaf: None, delete_key: None, delete_join: None, statement_checks: Some((checks, eval)) }
    }

    pub(crate) fn direct(&mut self) -> StatementRows<'_, 'a> {
        StatementRows { writer: self, terms: None, probing_conflict: false, source_leaf: None, delete_key: None, delete_join: None, statement_checks: None }
    }
}

impl StatementRows<'_, '_> {
    /// Keep the candidate after BEFORE INSERT and generation. EXCLUDED,
    /// arbiter expressions and duplicate detection must see this exact row.
    pub(crate) fn insert_with_arbiters<'a>(
        &mut self, target: &Relation, row: &'a [ScalarValue], arbiters: Option<&[engine::TabletId]>,
    ) -> error::Result<(bool, std::borrow::Cow<'a, [ScalarValue]>)> {
        let storage = self.writer.route(target, row)?;
        let normalized = self.writer.normalize(
            storage.leaf_values(row)?,
            storage,
            None,
            self.statement_checks.map(|(_, ctx)| ctx),
        )?;
        let inserted = self.insert_normalized(target, storage, &normalized, arbiters)?;
        if let Some(stats) = self.terms.map(|terms| &terms.insert) {
            let mut current = stats.get();
            if inserted { current.inserted += 1; }
            else if self.writer.update_rule.is_none() { current.conflicts += 1; }
            stats.set(current);
        }
        Ok((inserted, normalized))
    }

    // Rule actions see the original statement snapshot. Route a matching
    // pair through UPDATE so constraints, indexes and references see both
    // row images even when the original statement was a DELETE.
    fn update_by_rule(
        &mut self, table: &Relation, before: &[ScalarValue], image: &[ScalarValue],
    ) -> error::Result<bool> {
        let rule = self.writer.update_rule.as_ref().ok_or_else(sql_error::invalid_row)?;
        let mut after = before.to_vec();
        let mut assigned = Vec::new();
        for (slot, expr) in &rule.fields {
            after[*slot] = self.writer.session.evaluate_rule(self.writer.tx, expr, image)?;
            assigned.push(table.codec().columns()[*slot].id);
        }
        self.writer.direct().update(table, before, &after, &assigned, false)
    }

    fn insert_normalized(
        &mut self, target: &Relation, storage: &Relation, row: &[ScalarValue], arbiters: Option<&[engine::TabletId]>,
    ) -> error::Result<bool> {
        if let Some(rule) = &self.writer.update_rule {
            if arbiters.is_some() { return Err(sql_error::unsupported()); }
            let slot = rule.key;
            if let Some(value) = row[slot].as_i64().map_err(physical_expr::Error::from)? {
                let key = crate::write::PrimaryKeyLookup { column: storage.codec().columns()[slot].id, value };
                if storage.primary_probe(key.column).is_none() { return Err(sql_error::unsupported()); }
                let mut scan = self.writer.direct();
                scan.delete_key = Some(key);
                let mut found = None;
                scan.visit(storage, ScanBounds::Full, |prior| { found = Some(prior); Ok(()) })?;
                let updated = if let Some(prior) = &found {
                    self.update_by_rule(storage, prior.values(), row)?
                } else {
                    false
                };
                if let Some(trace) = self.terms.and_then(|t| t.insert_rule.as_deref()) {
                    let mut stats = trace.get();
                    stats.probes += 1;
                    stats.hits += u64::from(found.is_some());
                    stats.updated += u64::from(updated);
                    trace.set(stats);
                }
                if found.is_some() { return Ok(false); }
            }
        }
        self.check_constraints(storage, row)
            .map_err(|e| crate::diagnostic::check_failure(&self.writer.details, self.writer.date_style, e, storage, row))?;
        let leaf = storage.leaf()?;
        check_policy(self.writer, target, storage, row)?;
        let temporary_id = self.writer.session.temporary_row_id(self.writer.engine, self.writer.tx, storage)?;
        let insert = || self.writer.rows.insert_with_arbiters(
            leaf, row, temporary_id.as_ref().map(|f| f as &_), arbiters.unwrap_or_default(),
        );
        let diagnostic = |error| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, error, storage, row);
        let physical_key = if let Some(targets) = arbiters {
            if targets.is_empty() {
                if let Some(key) = storage.indexes().iter().find(|i| i.timing != catalog::ConstraintTiming::Immediate) {
                    return Err(crate::diagnostic::deferred_arbiter(storage, key));
                }
            }
            // No concurrent writer can race a precheck of our temporary
            // heap. Avoid allocating a tuple position for a known conflict.
            // The normal insert remains authoritative for other arbiters.
            if storage.is_temporary() {
                for index in &leaf.indexes {
                    if !index.unique || index.predicate.is_some()
                        || (!targets.is_empty() && !targets.contains(&index.tablet))
                    {
                        continue;
                    }
                    let Some((_, Some(slots))) = storage.unique_key(index.tablet) else { continue };
                    if slots.iter().any(|&slot| row[slot].is_null()) { continue; }
                    let columns = slots.iter().map(|&slot| leaf.codec.columns()[slot].id).collect::<Vec<_>>();
                    let Ok(probe) = leaf.unique_probe(Some(index), &columns) else { continue };
                    let values = slots.iter().map(|&slot| row[slot].clone()).collect::<Vec<_>>();
                    let view = self.writer.engine.statement_current_snapshot(self.writer.tx, self.writer.statement)?;
                    let read = self.writer.engine.read(probe.tablet, &view, None)?;
                    if probe.contains(&read, &values)? { return Ok(false); }
                }
            }
            // The base row and earlier index entries may already be staged
            // when a later unique index reports a conflict.
            let result = self.writer.engine.with_savepoint(self.writer.tx, || insert().map_err(error::Error::from));
            match result {
                Ok(key) => key,
                Err(error) => return match error.downcast::<row_store::Error>() {
                    Ok(row_store::Error::DuplicateKey { tablet } | row_store::Error::ExclusionConflict { tablet, .. })
                        if targets.is_empty() || targets.contains(&tablet) => Ok(false),
                    Ok(other) => Err(diagnostic(other)),
                    Err(other) => Err(other),
                },
            }
        } else {
            insert().map_err(diagnostic)?
        };
        self.check_view(storage, row)?;
        let image = storage.parent_values(row)?;
        let written = WrittenRow { image: &image, key: &physical_key, replaces_own: false };
        self.writer.references.record(self.writer.resolver, self.writer.snapshot, target, storage, false, None, Some(written))?;
        let captured = self.writer.transitions.capture(catalog::TriggerEvent::Insert, None, Some(&image), &self.writer.session.memory)?;
        self.writer.queue_after_row(storage, catalog::TriggerEvent::Insert, None, Some(row), &[], captured)?;
        if let Some(rows) = &mut self.writer.returned {
            if target.is_partitioned() && self.writer.return_xids {
                check_routed_tuple(storage)?;
            }
            let mut values = image.into_owned();
            if target.has_rowid() && super::has_heap_locator(storage) {
                values[0] = ScalarValue::bigint(row_store::LocatorBitmap::locator(&physical_key)?);
            }
            if self.writer.return_images {
                let width = values.len();
                values.resize(2 * width, ScalarValue::NULL);
                values.extend_from_within(..width);
            }
            rows.push(ReturnedRow {
                row: Row::from_values(values), event: catalog::TriggerEvent::Insert,
                old_table: storage.oid(), old_xmin: None, table: storage.oid(),
            });
        }
        Ok(true)
    }

    /// Nested writes share the storage statement, never the outer relation's
    /// actions, pending FK changes or transition rows.
    fn check_constraints(&self, leaf: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        let Some((_, context)) = self.statement_checks else {
            return leaf.check_row(row, self.writer.notice, None);
        };
        leaf.check_row(row, self.writer.notice, Some(&|function, args| {
            Ok(context.functions.services.call(function, args).map_err(physical_expr::Error::from)?)
        }))
    }

    fn check_view(&self, leaf: &Relation, row: &[ScalarValue]) -> error::Result<()> {
        let Some((checks, context)) = self.statement_checks else { return Ok(()) };
        if checks.is_empty() { return Ok(()); }
        let parent = leaf.parent_values(row)?;
        for check in checks {
            let accepts = || check.accepts(&parent, context);
            let accepted = match self.terms.and_then(|t| t.view_filters.as_deref()) {
                Some(filters) => filters.check(accepts),
                None => accepts(),
            };
            if !accepted? {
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

fn check_policy(writer: &Writer<'_>, target: &Relation, leaf: &Relation, row: &[ScalarValue]) -> error::Result<()> {
    if !target.has_row_security() { return Ok(()); }
    let image = leaf.parent_values(row)?;
    let evaluate = |definition: &str| writer.session.policy_check(writer, target, &image, definition);
    let name = match target.policy_decision(&image, true, evaluate)? {
        catalog::PolicyDecision::Allowed => return Ok(()),
        catalog::PolicyDecision::Denied => String::new(),
        catalog::PolicyDecision::Restricted(name) => format!(r#" "{name}""#),
    };
    Err(sql_error::Diagnostic::error(sql_error::SqlState::INSUFFICIENT_PRIVILEGE,
        format!(r#"new row violates row-level security policy{name} for table "{}""#, target.name)).into())
}

/// The rule equates the same immediate unique column on OLD and the
/// update target. NULLs never match. A key can satisfy only one outer row.
#[derive(Default)]
struct MaterializedOld {
    keys: Vec<i64>,
    next: usize,
    sorted: bool,
}

impl MaterializedOld {
    fn push(&mut self, key: i64, control: executor::ExecContext<'_>, used: &mut usize) -> error::Result<()> {
        if self.keys.len() == self.keys.capacity() {
            let grow = self.keys.capacity().max(1);
            control.account_bytes(used, grow.saturating_mul(std::mem::size_of::<i64>()))?;
            self.keys.try_reserve_exact(grow).map_err(|_| sql_error::Diagnostic::error(
                sql_error::SqlState::OUT_OF_MEMORY, "out of memory"))?;
        }
        self.keys.push(key);
        Ok(())
    }

    fn matches(&mut self, key: i64, control: executor::ExecContext<'_>) -> error::Result<bool> {
        if !self.sorted {
            // Resume after the previous unique match. Both scans usually
            // visit the same keys in sequence, but need not agree on order.
            while let Some(&old) = self.keys.get(self.next) {
                control.check()?;
                self.next += 1;
                if old == key {
                    return Ok(true);
                }
            }
            // A different scan order or visibility can put the match
            // before the cursor. Reposition from the entire materialization
            // without repeatedly rewinding it for every remaining target.
            control.check()?;
            self.keys.sort_unstable();
            control.check()?;
            self.sorted = true;
        }
        Ok(self.keys.binary_search(&key).is_ok())
    }
}

impl crate::write::DeleteRuleJoin {
    fn visit<const TRACK: bool>(
        &self, storage: &Relation, engine: &engine::StorageEngine, snapshot: &engine::Snapshot,
        control: executor::ExecContext<'_>,
        probe_bound: &dyn Fn(&row_store::UniqueProbe, i64) -> error::Result<Option<row_store::RowKey>>,
        consume: &mut dyn FnMut(Row) -> error::Result<()>, counts: &mut crate::write::RuleMetrics,
    ) -> error::Result<()> {
        let key = |row: &Row| -> error::Result<Option<i64>> {
            let value = row.values().get(self.slot).ok_or_else(sql_error::invalid_row)?;
            Ok(value.as_i64().map_err(physical_expr::Error::from)?)
        };
        if TRACK { counts.target.loops += 1; }
        control.check()?;
        let crate::write::DeleteRulePath::Point { value, index } = &self.path else {
            // Collect OLD before any assignment can change a rule key.
            let read = engine.read(storage.leaf()?.base.tablet, snapshot, None)?;
            let mut inner = MaterializedOld::default();
            let mut used = 0;
            if TRACK { counts.original.loops += 1; }
            let mut originals = scan(storage, storage, &read, ScanBounds::Full)?;
            while let Some(old) = originals.advance()? {
                control.check()?;
                if TRACK { counts.original.rows += 1; }
                if let Some(value) = key(&old)? {
                    inner.push(value, control, &mut used)?;
                }
            }
            let mut targets = scan(storage, storage, &read, ScanBounds::Full)?;
            while let Some(target) = targets.advance()? {
                control.check()?;
                if TRACK { counts.target.rows += 1; }
                let Some(value) = key(&target)? else { continue };
                if TRACK { counts.materialized.loops += 1; }
                if inner.matches(value, control)? {
                    if TRACK { counts.materialized.rows += 1; }
                    // The unrestricted path retains every match in
                    // read_images until both scans have finished.
                    let fields = target.into_values();
                    control.account_rows(&mut used, std::slice::from_ref(&fields))?;
                    consume(Row::from_values(fields))?;
                }
            }
            return Ok(());
        };
        let bounds = || match index {
            Some((_, probe)) => probe_bound(probe, *value),
            None => Ok(Some(row_store::RowKey::new())),
        };
        fn selection(key: &[u8]) -> ScanBounds<'_> {
            if key.is_empty() { ScanBounds::Full } else { ScanBounds::Encoded(key) }
        }
        let Some(outer) = bounds()? else { return Ok(()) };
        let read = engine.read(storage.leaf()?.base.tablet, snapshot, None)?;
        let mut targets = scan(storage, storage, &read, selection(&outer))?;
        while let Some(target) = targets.advance()? {
            control.check()?;
            if key(&target)? != Some(*value) {
                if TRACK { counts.target.removed += 1; }
                continue;
            }
            if TRACK { counts.target.rows += 1; counts.original.loops += 1; }
            let Some(inner) = bounds()? else { continue };
            let mut originals = scan(storage, storage, &read, selection(&inner))?;
            while let Some(old) = originals.advance()? {
                control.check()?;
                if key(&old)? == Some(*value) {
                    // read_images evaluates residual DELETE filters here.
                    // The unique key identifies this same target row.
                    if TRACK { counts.original.rows += 1; }
                    consume(old)?;
                    break;
                }
                if TRACK { counts.original.removed += 1; }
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
        self.writer.identity_value(storage, slot)
    }

    fn visit(
        &mut self,
        storage: &Relation,
        selection: ScanBounds,
        consume: impl FnMut(Self::Row<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        self.visit_images(storage, selection, None, consume)
    }

    fn visit_images(
        &mut self,
        storage: &Relation,
        selection: ScanBounds,
        sample: Option<&std::cell::Cell<executor::ImageStats>>,
        mut consume: impl FnMut(Self::Row<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        let current;
        let snapshot = if self.probing_conflict {
            current = self.writer.engine.statement_current_snapshot(self.writer.tx, self.writer.statement)?;
            &current
        } else {
            self.writer.snapshot
        };
        let probe_bound = |probe: &row_store::UniqueProbe, value: i64| -> error::Result<Option<row_store::RowKey>> {
            let index = self.writer.engine.read(probe.tablet, snapshot, None)?;
            let value = probe.key(&[ScalarValue::bigint(value)])?;
            let Some(row) = index.get_many(&[&value])?.pop().flatten() else { return Ok(None) };
            let locator = probe.locator(storage.leaf()?.base.tablet, &value, &row.value)?;
            Ok(Some(row_store::RowKey::from_slice(locator)))
        };
        if let Some((join, control)) = self.delete_join {
            let mut counts = crate::write::RuleMetrics::default();
            if let Some(trace) = self.terms.and_then(|t| t.rule_metrics.as_deref()) {
                counts = trace.get();
                join.visit::<true>(storage, self.writer.engine, snapshot, control, &probe_bound, &mut consume, &mut counts)?;
                trace.set(counts);
                return Ok(());
            }
            return join.visit::<false>(storage, self.writer.engine, snapshot, control, &probe_bound, &mut consume, &mut counts);
        }
        use crate::write::Interval;
        let clocks = sample.and_then(|counts| Some((counts, self.terms?.scan_times.as_ref()?)));
        // A unique-key lookup is part of the same physical scan, including misses.
        let mut probe_start = None;
        let probed;
        let mut selection = selection;
        if let Some(key) = self.delete_key {
            if let Some((_, probe)) = storage.primary_probe(key.column) {
                probe_start = clocks.map(|_| Interval::start());
                let Some(bounds) = probe_bound(&probe, key.value)? else {
                    if let (Some((_, times)), Some(start)) = (clocks, probe_start) {
                        let mut times = times.borrow_mut();
                        times.leaves.resize_with(1, Default::default);
                        times.leaves[0].record(start.finish());
                    }
                    return Ok(());
                };
                probed = bounds;
                selection = ScanBounds::Encoded(&probed);
            }
        }
        let mut append = clocks.filter(|_| storage.leaves().len() > 1).map(|_| Interval::start());
        for (slot, leaf) in storage.leaves().iter().enumerate() {
            if self.source_leaf.is_some_and(|id| id != leaf.oid()) { continue; }
            let timing = clocks.map(|(counts, times)| {
                (counts, times, probe_start.take().unwrap_or_else(Interval::start))
            });
            let read = self.writer
                .engine
                .read(leaf.leaf()?.base.tablet, snapshot, None)?;
            let rows = scan(storage, leaf, &read, selection)?;
            let start = sample.filter(|_| storage.is_partitioned()).map(|s| (s, s.get()));
            if let Some((counts, times, mut scan)) = timing {
                let before = counts.get().rows;
                let mut pending = true;
                rows.visit(self.probing_conflict, |row| {
                    consume(row)?;
                    // Filtering precedes delivery of the first qualifying image.
                    if pending && counts.get().rows != before {
                        scan.delivered();
                        if let Some(append) = &mut append {
                            append.delivered();
                        }
                        pending = false;
                    }
                    Ok(())
                })?;
                let elapsed = scan.finish();
                let mut times = times.borrow_mut();
                times.leaves.resize_with(storage.leaves().len(), Default::default);
                times.leaves[slot].record(elapsed);
            } else {
                rows.visit(self.probing_conflict, &mut consume)?;
            }
            if let (Some((counts, before)), Some(terms)) = (start, self.terms) {
                let mut members = terms.leaf_images.borrow_mut();
                members.resize(storage.leaves().len(), Default::default());
                let stats = &mut members[slot];
                stats.loops += 1;
                stats.rows += counts.get().rows - before.rows;
                stats.removed += counts.get().removed - before.removed;
            }
        }
        if let (Some((_, clocks)), Some(append)) = (clocks, append) {
            clocks.borrow_mut().append.record(append.finish());
        }
        Ok(())
    }

    fn image_stats(&self) -> Option<&std::cell::Cell<executor::ImageStats>> {
        self.terms.map(|terms| &terms.images)
    }

    fn finish_insert(&mut self, inputs: usize) {
        if let Some(terms) = self.terms {
            terms.finish_insert(inputs);
        }
    }

    fn prepare_insert(&mut self, storage: &Relation, rows: usize) -> error::Result<()> {
        if !storage.is_temporary() && !storage.is_partitioned() && super::has_heap_locator(storage) {
            self.writer.rows.reserve_hidden_ids(storage.leaf()?.base.tablet, rows)?;
        }
        Ok(())
    }

    fn insert(&mut self, storage: &Relation, row: &[ScalarValue], on_conflict_do_nothing: bool)
        -> error::Result<bool> {
        if self.writer.filter_statement(&[], row)? { return Ok(false); }
        let Some(row) = self.writer.before_insert(storage, row)? else { return Ok(false) };
        self.insert_with_arbiters(storage, &row, on_conflict_do_nothing.then_some(&[])).map(|(inserted, _)| inserted)
    }

    fn order_deletes(&self, storage: &Relation, rows: &mut [Row]) -> error::Result<()> {
        self.writer.references.order_deletes(storage, rows)
    }

    fn delete(&mut self, storage: &Relation, row: &[ScalarValue]) -> error::Result<bool> {
        if self.writer.filter_statement(row, &[])? { return Ok(false); }
        if let Some(rule) = &self.writer.update_rule {
            // SQL equality does not match NULL to itself. The UPDATE
            // captures its own RETURNING row, but no DELETE was performed.
            if !row[rule.key].is_null() {
                self.update_by_rule(storage, row, row)?;
            }
            return Ok(false);
        }
        let leaf = storage.route(row)?;
        if self.writer.modified_in_with(leaf, row)? {
            return Ok(false);
        }
        self.writer
            .lock_before_trigger(leaf, row, None, self.writer.snapshot)?;
        if self
            .writer
            .before_row(storage, leaf, Some(row), None, &[])?
            .is_none()
        {
            return Ok(false);
        }
        let target = storage;
        let storage = leaf;
        let values = storage.leaf_values(row)?;
        self.writer.check_reentry(storage, &values, Modification::Delete)?;
        self.writer.reserve_old_key(storage, &values)?;
        let old_xmin = if self.writer.return_old_xmin {
            let leaf = storage.leaf()?;
            let key = row_store::row_key(&leaf.codec, &values)?;
            let read = self.writer.engine.read(leaf.base.tablet, self.writer.snapshot, Some(&[storage_row::Layout::WRITER_XID]))?;
            let mut cursor = scan(storage, storage, &read, ScanBounds::Encoded(&key))?;
            cursor.advance_with_writer()?.and_then(|(_, writer)| writer)
        } else {
            None
        };
        self.writer.references.record(self.writer.resolver, self.writer.snapshot, target, storage, false, Some(row), None)?;
        if storage.is_system() {
            if storage.oid() != catalog::Oid(2608) { return Err(sql_error::unsupported()); }
            let key = values[storage.codec().primary_slot()].as_i64().map_err(physical_expr::Error::from)?
                .ok_or_else(sql_error::invalid_row)?;
            let tx = self.writer.engine.catalog_transaction(self.writer.tx);
            let snapshot = self.writer.engine.catalog_snapshot(self.writer.tx)?;
            self.writer.session.statement_catalog()?.edit(&tx, &snapshot).delete_dependency(key)?;
            self.writer.trigger_checks.catalog_changed = true;
        } else {
            self.writer.rows.delete(storage.leaf()?, &values)
                .map_err(|e| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, e, storage, &values))?;
        }
        let captured = self.writer.transitions.capture(catalog::TriggerEvent::Delete, Some(row), None, &self.writer.session.memory)?;
        self.writer.queue_after_row(storage, catalog::TriggerEvent::Delete, Some(&values), None, &[], captured)?;
        if let Some(rows) = &mut self.writer.returned {
            let mut values = row.to_vec();
            if self.writer.return_images {
                values.extend_from_slice(row);
                values.resize(3 * row.len(), ScalarValue::NULL);
            }
            rows.push(ReturnedRow {
                row: Row::from_values(values), event: catalog::TriggerEvent::Delete,
                old_table: storage.oid(), old_xmin, table: storage.oid(),
            });
        }
        Ok(true)
    }

    fn update(
        &mut self,
        storage: &Relation,
        before: &[ScalarValue],
        after: &[ScalarValue],
        assigned: &[u64],
        partial: bool,
    ) -> error::Result<bool> {
        let refreshed = self
            .writer
            .refresh_composite_update(storage, before, after)?;
        let (storage, before, after) = match &refreshed {
            Some(row) => (&row.storage, row.before.as_slice(), row.after.as_slice()),
            None => (storage, before, after),
        };
        if self.writer.filter_statement(before, after)? { return Ok(false); }
        for (prior, condition) in &self.writer.suppress {
            let image = if *prior { before } else { after };
            if self.writer.session.evaluate_rule(self.writer.tx, condition, image)? == ScalarValue::boolean(true) {
                if let Some(terms) = self.terms {
                    terms.suppressed.set(terms.suppressed.get() + 1);
                }
                return Ok(false);
            }
        }
        let source = storage.route(before)?;
        if self.writer.modified_in_with(source, before)? {
            return Ok(false);
        }
        let snapshot = refreshed
            .as_ref()
            .map_or(self.writer.snapshot, |row| &row.snapshot);
        self.writer
            .lock_before_trigger(source, before, Some(assigned), snapshot)?;
        let Some(candidate) =
            self.writer
                .before_row(storage, source, Some(before), Some(after), assigned)?
        else {
            return Ok(false);
        };
        // UPDATE OF is selected by the original SET list. Persistence and
        // index maintenance must also see fields changed by BEFORE triggers.
        let mut written = std::borrow::Cow::Borrowed(assigned);
        if matches!(candidate, std::borrow::Cow::Owned(_)) {
            for (slot, (input, output)) in after.iter().zip(candidate.iter()).enumerate() {
                let id = storage.codec().columns()[slot].id;
                if input != output && !written.contains(&id) {
                    written.to_mut().push(id);
                }
            }
        }
        let after = candidate.as_ref();
        let target_columns = assigned;
        let old = before;
        let dest = self.writer.route(storage, after)?;
        let original = source.leaf_values(before)?;
        let before = original.as_ref();
        let moved = source.oid() != dest.oid();
        // Cross-partition UPDATE is one logical change, but the source
        // DELETE must be visible to SQL in the destination BEFORE INSERT.
        let moved_image;
        let after = if moved {
            self.writer.reserve_old_key(source, before)?;
            if self.writer.before_row(storage, source, Some(old), None, &[])?.is_none() {
                return Ok(false);
            }
            self.writer.check_reentry(source, before, Modification::Delete)?;
            self.writer.record_departure(storage, source, before)?;
            self.writer.rows.delete(source.leaf()?, before)?;
            self.writer.queue_after_row(source, catalog::TriggerEvent::Delete, Some(before), None, &[], Default::default())?;
            let Some(image) = self.writer.before_row(storage, dest, None, Some(after), &[])? else {
                self.writer.references.record(self.writer.resolver, self.writer.snapshot, storage, source, true, Some(old), None)?;
                self.writer.queue_references();
                return Ok(false);
            };
            moved_image = image;
            moved_image.as_ref()
        } else { after };
        let values = dest.leaf_values(after)?;
        let mut ids = dest.leaf_ids(&written)?;
        for (slot, _) in dest.generated_columns() {
            let id = dest.codec().columns()[*slot].id;
            if !ids.contains(&id) {
                ids.to_mut().push(id);
            }
        }
        let assigned = ids.as_ref();
        let normalized = self.writer.normalize(
            values,
            dest,
            (!moved).then_some(assigned),
            self.statement_checks.map(|(_, ctx)| ctx),
        )?;
        let after = normalized.as_ref();
        check_policy(self.writer, storage, dest, after)?;
        self.check_constraints(dest, after)
            .map_err(|e| crate::diagnostic::check_failure(&self.writer.details, self.writer.date_style, e, dest, after))?;
        // A key-share holder allows non-key changes. Use final values
        // after BEFORE triggers and stored generated columns.
        let codec = source.codec();
        let changed = !moved && codec.primary_slots().iter().any(|&i| before[i] != after[i])
            && row_store::row_key(codec, before)? != row_store::row_key(codec, after)?;
        // A field/subscript assignment builds a replacement value. On an
        // unindexed heap we can place that version at a fresh locator without
        // rewriting any index entries. This is not a logical key change.
        let new_version = partial && !moved && super::has_heap_locator(source)
            && !source.is_system() && source.leaf()?.indexes.is_empty();
        if !moved && (changed
            || source.leaf()?.indexes.iter().filter(|i| i.unique && i.predicate.is_none())
                .filter_map(|i| source.unique_key(i.tablet)?.1)
                .any(|slots| slots.iter().any(|&slot| before[slot] != after[slot])))
        {
            self.writer.reserve_old_key(source, before)?;
        }
        if !moved {
            self.writer
                .check_reentry_since(source, before, Modification::Update, snapshot)?;
        }
        let image = dest.parent_values(after)?;
        // The destination key is final only after stored columns have been
        // generated. A new leaf allocates its own hidden locator on insert.
        let replaces_own = !moved && self.writer.references.replaces_own(self.writer.snapshot, source, before)?;
        let temporary_id = self.writer.session.temporary_row_id(self.writer.engine, self.writer.tx, dest)?;
        let physical_key = if source.is_system() {
            if moved || source.oid() != catalog::RELATION_CATALOG {
                return Err(sql_error::unsupported());
            }
            let codec = source.codec();
            let slot = codec.columns().iter().position(|c| c.name == b"reltuples")
                .ok_or_else(sql_error::invalid_row)?;
            if assigned != [codec.columns()[slot].id]
                || before.iter().zip(after).enumerate().any(|(i, (a, b))| i != slot && a != b)
            {
                return Err(sql_error::unsupported());
            }
            let id = before[codec.primary_slot()].as_i64().map_err(physical_expr::Error::from)?
                .ok_or_else(sql_error::invalid_row)?;
            let estimate = |row: &[ScalarValue]| -> error::Result<f32> {
                Ok(row[slot].as_float().map_err(physical_expr::Error::from)?.ok_or_else(sql_error::invalid_row)? as f32)
            };
            let tx = self.writer.engine.catalog_transaction(self.writer.tx);
            let snapshot = self.writer.engine.catalog_snapshot(self.writer.tx)?;
            self.writer.session.statement_catalog()?.edit(&tx, &snapshot).update_cardinality(
                catalog::Oid(id.try_into().map_err(|_| sql_error::invalid_row())?), estimate(before)?, estimate(after)?)?;
            self.writer.trigger_checks.catalog_changed = true;
            row_store::row_key(codec, before)?
        } else if moved || changed || new_version {
            // The row writer already checks NoKeyUpdate conflicts on every
            // mutation. Only DELETE and actual key changes reserve Update.
            if !moved { self.writer.rows.delete(source.leaf()?, before)?; }
            let key = self.writer.rows.insert_returning_key(dest.leaf()?, after, temporary_id.as_ref().map(|f| f as &_))
                .map_err(|e| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, e, dest, after))?;
            if new_version && !source.is_temporary() {
                self.writer.rows.statement().link_heap_version(
                    source.leaf()?.base.tablet, &row_store::row_key(codec, before)?, &key)?;
            }
            key
        } else {
            self.writer.rows.update(source.leaf()?, before, after, assigned)
                .map_err(|error| crate::diagnostic::write_failure(&self.writer.details, self.writer.date_style, error, source, after))?
        };
        let written = WrittenRow { image: &image, key: &physical_key, replaces_own };
        self.writer.references.record(self.writer.resolver, self.writer.snapshot, storage, dest, moved, Some(old), Some(written))?;
        self.check_view(dest, after)?;
        let captured = self.writer.transitions.capture(catalog::TriggerEvent::Update, Some(old), Some(&image), &self.writer.session.memory)?;
        if moved {
            self.writer.queue_after_row(dest, catalog::TriggerEvent::Insert, None, Some(after), &[], captured)?;
        } else {
            self.writer.queue_after_row(dest, catalog::TriggerEvent::Update, Some(before), Some(after), target_columns, captured)?;
        }
        if let Some(rows) = &mut self.writer.returned {
            if moved && self.writer.return_xids {
                check_routed_tuple(dest)?;
            }
            let mut values = image.to_vec();
            if storage.has_rowid() {
                values[0] = ScalarValue::bigint(row_store::LocatorBitmap::locator(&physical_key)?);
            }
            if self.writer.return_images {
                let width = values.len();
                values.extend_from_slice(old);
                values.extend_from_within(..width);
            }
            rows.push(ReturnedRow {
                row: Row::from_values(values), event: catalog::TriggerEvent::Update,
                old_table: source.oid(), old_xmin: None, table: dest.oid(),
            });
        }
        Ok(true)
    }
}

// Routing a matching row layout keeps the virtual input slot. Conversion
// materializes a leaf tuple, which also carries transaction attributes.
fn check_routed_tuple(leaf: &Relation) -> error::Result<()> {
    if !leaf.converts_partition_row() {
        return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
            "cannot retrieve a system column in this context").into());
    }
    Ok(())
}
