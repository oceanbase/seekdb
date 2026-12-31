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

//! Internal AFTER ROW triggers for deferrable index constraints. A mode
//! belongs to the physical index's trigger, while SET CONSTRAINTS names
//! the logical constraint at the root of the index tree.
use super::Writer;
use catalog::{ConstraintTiming, Oid, Relation};
use std::{ops::Bound::Included, sync::Arc};
use values::ScalarValue;

pub(super) struct Plan {
    name: String,
    relation: Relation,
    constraint: Oid,
    index: Oid,
    tablet: engine::TabletId,
    timing: ConstraintTiming,
    details: crate::diagnostic::RowDetails,
    style: sql_types::postgres::DateStyle,
}

impl Plan {
    pub(super) fn bind(writer: &Writer<'_>, table: &Relation) -> error::Result<Vec<Arc<Self>>> {
        let mut plans = Vec::new();
        for index in table.indexes() {
            if index.timing == ConstraintTiming::Immediate {
                continue;
            }
            let Some((constraint, name)) = writer.resolver.index_recheck_trigger(
                table.oid(),
                index.oid,
                writer.session.is_replica(),
            )?
            else {
                continue;
            };
            plans.push(Arc::new(Self {
                name,
                constraint,
                index: index.oid,
                tablet: table.index_target(index.oid)?.tablet,
                relation: table.clone(),
                timing: index.timing,
                details: writer.details.clone(),
                style: writer.date_style,
            }));
        }
        Ok(plans)
    }

    pub(super) fn capture(
        self: &Arc<Self>,
        table: &Relation,
        row: &[ScalarValue],
        primary: &[u8],
        position: engine::WritePosition,
    ) -> error::Result<Option<IndexRecheck>> {
        let target = table.index_target(self.index)?;
        let row = table.leaf_values(row)?;
        Ok(target
            .constraint_key(table.codec(), &row, Default::default())?
            .map(|key| IndexRecheck {
                plan: self.clone(),
                key,
                primary: row_store::RowKey::from_slice(primary),
                position,
            }))
    }
}

pub(crate) struct IndexRecheck {
    plan: Arc<Plan>,
    key: Vec<u8>,
    primary: row_store::RowKey,
    position: engine::WritePosition,
}

impl IndexRecheck {
    pub(crate) fn name(&self) -> &str {
        &self.plan.name
    }
    pub(crate) fn deferred(&self, session: &crate::Session) -> bool {
        session.defers_constraint(self.plan.constraint, self.plan.timing)
    }
    pub(super) fn relation(&self) -> Oid {
        self.plan.relation.oid()
    }
    pub(super) fn constraint(&self) -> Oid {
        self.plan.constraint
    }

    /// Only a potential conflict creates a pending trigger for DDL.
    /// An uncontested key still needs the final concurrent-writer check.
    pub(crate) fn conflict(
        &self,
        engine: &engine::DatabaseStore,
        snapshot: &engine::Snapshot,
    ) -> error::Result<bool> {
        self.conflict_on(engine, snapshot, self.plan.tablet)
    }

    fn conflict_on(
        &self,
        engine: &engine::DatabaseStore,
        snapshot: &engine::Snapshot,
        tablet: engine::TabletId,
    ) -> error::Result<bool> {
        let index = engine.read(tablet, snapshot, None)?;
        // A deferrable entry appends the physical locator to the key. Look
        // for a second live locator with the same prefix. Existing duplicates
        // on unrelated keys may predate ENABLE TRIGGER.
        let upper = row_store::prefix_end(self.key.clone());
        let matches = index.scan(engine::ScanRange {
            lower: Included(&self.key),
            upper: upper.as_deref().map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
            reverse: false,
            limit: usize::MAX,
        })?;
        // A later insertion by this transaction owns its own recheck. It
        // must get a chance to run its earlier AFTER triggers first. A
        // concurrent commit, however, must be considered at this boundary.
        for entry in matches {
            let (key, payload) = entry?;
            if self.plan.relation.codec().index_locator(&key, &payload.value)? != self.primary.as_slice()
                && !snapshot.changed_since(tablet, &key, self.position)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn validate(
        &self,
        store: &crate::RowStore,
        tx: &engine::Transaction,
    ) -> error::Result<()> {
        let engine = store.engine();
        let catalog = store.catalog()?;
        let plan = &self.plan;
        // Serialize final checks before taking a fresh snapshot. Concurrent
        // transactions must not both validate against an absent committed key.
        catalog.lock_relation(
            &engine.catalog_transaction(tx),
            plan.index,
            engine::ObjectLockMode::Exclusive,
            false,
        )?;
        let snapshot = engine.catalog_snapshot(tx)?;
        if !catalog.resolver(&snapshot).has_index(plan.index)? {
            return Ok(());
        }
        let table = catalog.key_relation(&snapshot, plan.relation.oid())?;
        let target = table.index_target(plan.index)?;
        if !self.conflict_on(engine, &snapshot, target.tablet)? {
            return Ok(());
        }
        // An earlier event may have deleted or replaced the precise tuple
        // whose index insertion requested this recheck.
        let base = engine.read(table.leaf()?.base.tablet, &snapshot, None)?;
        let mut rows = row_store::scan_bytes(table.codec(), &base, None, Included(&self.primary), Included(&self.primary))?;
        let Some(row) = rows.advance()? else {
            return Ok(());
        };
        if target.constraint_key(table.codec(), row.values(), Default::default())?.as_ref() != Some(&self.key) {
            return Ok(());
        }
        let error = row_store::Error::DuplicateKey {
            tablet: target.tablet,
        };
        Err(crate::diagnostic::write_failure(
            &plan.details,
            plan.style,
            error,
            &table,
            row.values(),
        ))
    }
}
