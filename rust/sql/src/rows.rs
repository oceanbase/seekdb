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

use crate::select::ReadSource;
use crate::RowStore;
use crate::write::ModifyTarget;
use crate::select::ScanParameters;
use crate::{ColumnDefault, ReadCatalog, ReadTable, TableReference, WriteColumn, WriteTable};
use catalog::{Oid, Relation};
use catalog_types::FulltextIndex;
use engine::{Snapshot, Transaction};
use std::cell::RefCell;
use sql_types::postgres::acl::Privileges;

mod exclusion;
mod scan;
mod single_copy;
mod tuple;
pub(crate) mod write;
mod views;
pub(crate) use views::{bind_view_action, JoinedView, UpdateAction};
pub(crate) mod references;
mod recheck;
pub(crate) use recheck::IndexRecheck;
mod deferred;
pub(crate) use deferred::{ConstraintEvents, DeferredChecks};
mod rule;
pub(crate) use rule::{RuleRows, RowAction, RowInput, RuleStats};
pub(crate) use write::{Writer, KeyUpdate};

/// A relation version identifies a catalog object. Its separate scan
/// bindings may have different ONLY clauses and partition restrictions.
#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub(crate) struct BindingId {
    pub version: catalog::RelationVersion,
    source: ScanSource,
}

impl BindingId {
    pub(crate) fn common_slot(&self) -> Option<usize> {
        if let ScanSource::Common { slot, .. } = self.source { Some(slot) } else { None }
    }

    pub(crate) fn is_virtual(&self) -> bool {
        !matches!(self.source, ScanSource::Stored(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanSource {
    Stored(usize),
    Virtual(VirtualSource),
    // A materialized result may be opened through several distinct ranges.
    Common { slot: usize, instance: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VirtualSource {
    System(catalog::SystemView),
    Toast,
    Sequence,
}

impl VirtualSource {
    fn resolve(relation: &catalog::ResolvedRelation<'_, '_>) -> Option<Self> {
        if relation.is_toast() {
            Some(Self::Toast)
        } else if relation.is_sequence() {
            Some(Self::Sequence)
        } else {
            catalog::SystemView::from_oid(relation.oid()).map(Self::System)
        }
    }

    fn fields(self) -> &'static [(&'static str, Oid, bool)] {
        match self {
            Self::Toast => &[("chunk_id", Oid::OID, false), ("chunk_seq", Oid::INT4, false), ("chunk_data", Oid::BYTEA, false)],
            Self::Sequence => catalog::SEQUENCE_FIELDS,
            Self::System(view) => view.fields(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Binding {
    pub(crate) table: Relation,
    selected: Option<Vec<usize>>,
    partition_locks: Option<std::sync::Arc<PartitionLocks>>,
}

/// Different leaves can declare different physical keys. A locking query
/// projects tableoid followed by the union of their parent columns once.
struct PartitionLocks {
    targets: std::collections::BTreeMap<Oid, (usize, Vec<usize>)>,
}

impl PartitionLocks {
    fn build(table: &Relation) -> error::Result<(Vec<u64>, Self)> {
        use catalog_types::ColumnVisibility::Hidden;
        let mut columns = vec![catalog::TABLE_OID_COLUMN];
        let mut targets = std::collections::BTreeMap::new();
        for (index, leaf) in table.leaves().iter().enumerate() {
            let mut positions = Vec::new();
            for &slot in leaf.codec().primary_slots() {
                let key = &leaf.codec().columns()[slot];
                let column = table.codec().columns().iter().find(|parent| {
                    if key.visibility == Hidden {
                        parent.visibility == Hidden && parent.id == key.id
                    } else {
                        parent.visibility != Hidden && parent.name == key.name
                    }
                }).ok_or_else(sql_error::invalid_row)?;
                let position = columns.iter().position(|&id| id == column.id).unwrap_or_else(|| {
                    columns.push(column.id);
                    columns.len() - 1
                });
                positions.push(position);
            }
            targets.insert(leaf.oid(), (index, positions));
        }
        Ok((columns, Self { targets }))
    }
}

impl Binding {
    /// Resolve the exact physical key used by both LockRows and cursor rechecks.
    pub(crate) fn lock_key(&self, keys: &[values::ScalarValue]) -> error::Result<(engine::WriteTarget, row_store::RowKey)> {
        let relation = &self.table;
        Ok(if relation.is_partitioned() || relation.has_descendants() {
            let locks = self.partition_locks.as_ref().ok_or_else(sql_error::invalid_row)?;
            let oid = keys.first().ok_or_else(sql_error::invalid_row)?.as_i64().map_err(physical_expr::Error::from)?
                .and_then(|id| u32::try_from(id).ok()).ok_or_else(sql_error::invalid_row)?;
            let (index, positions) = locks.targets.get(&Oid(oid)).ok_or_else(sql_error::invalid_row)?;
            let leaf = &relation.leaves()[*index];
            let values = positions.iter().map(|&i| keys.get(i).cloned().ok_or_else(sql_error::invalid_row))
                .collect::<error::Result<Vec<_>>>()?;
            (leaf.leaf()?.base, leaf.codec().encode_primary(&values)?)
        } else {
            let codec = relation.codec();
            if keys.len() != codec.primary_slots().len() { return Err(sql_error::invalid_row()); }
            (relation.leaf()?.base, codec.encode_primary(keys)?)
        })
    }

    pub(crate) fn leaves(&self) -> impl Iterator<Item = (usize, &Relation)> {
        self.table.leaves().iter().enumerate().filter(|(i, _)| {
            self.selected.as_ref().is_none_or(|slots| slots.binary_search(i).is_ok())
        })
    }
}

#[derive(Clone)]
pub(crate) struct CommonRows {
    /// SEARCH / CYCLE columns are excluded from star expansion in the recursive term.
    pub implicit_suffix: Option<usize>,
    pub name: Vec<u8>,
    pub columns: Vec<crate::SelectColumn>,
    pub rows: std::sync::Arc<Vec<Vec<values::ScalarValue>>>,
}

pub(crate) struct Access<'a> {
    pub memory: &'a executor::MemoryBudget,
    /// One pending settings image for the whole write attempt, including
    /// the statements executed to materialize WITH definitions.
    pub statement_settings: Option<&'a RefCell<Option<Box<variables::SessionSettings>>>>,
    pub prepared: Option<&'a crate::session::prepared::Statements>,
    pub cursors: Option<crate::session::cursor::View<'a>>,
    pub common: &'a [CommonRows],
    pub transition_tables: &'a [CommonRows],
    pub settings: Option<(
        &'a dyn variables::instance::Configuration,
        &'a variables::SessionSettings,
    )>,
    pub path: catalog::SearchPath<'a>,
    pub bindings: RefCell<Vec<Binding>>,
    pub owner: Option<&'a Transaction>,
    pub statement: Option<&'a engine::Statement>,
    pub reads: Option<&'a RefCell<catalog::StatementReads>>,
    pub instance: &'a RowStore,
    pub snapshot: Snapshot,
}

pub(crate) fn table_name<'a>(source: TableReference<'a>) -> error::Result<catalog::TableName<'a>> {
    let table = std::str::from_utf8(source.name).map_err(|_| sql_error::syntax())?;
    let schema = match source.schema {
        Some(name) => std::str::from_utf8(name).map_err(|_| sql_error::syntax())?,
        None => "",
    };
    Ok(catalog::TableName { schema, table })
}

impl catalog::ILiteralOutput for Access<'_> {
    fn interval_style(&self) -> &str {
        match self.settings.and_then(|(_, s)| s.get(variables::Key::IntervalStyle)) {
            Some(variables::Value::Text(style)) => style,
            _ => "postgres",
        }
    }

    fn literal_output(&self, ty: Oid, typmod: i32, input: &str) -> Option<String> {
        use sql_types::postgres::{DateOrder, DateStyle};
        use variables::{Key, Value};
        let (_, settings) = self.settings?;
        if matches!(ty, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
            let Value::Text(style) = settings.get(Key::DateStyle)? else { return None };
            let Value::TimeZone(zone) = settings.get(Key::TimeZone)? else { return None };
            return sql_function::conversion::timestamp_literal(
                input, ty, typmod, DateOrder::from_style(style), DateStyle::parse(style),
                &crate::StatementClock(zone.clone()),
            );
        }
        let escape = matches!(settings.get(Key::ByteaOutput), Some(Value::Text(value)) if value == "escape");
        sql_function::literal_output(ty, input, self.interval_style(), escape)
    }
}

impl Access<'_> {
    fn aligned_scans<'a>(&self, tables: [&BindingId; 2], keys: std::ops::RangeInclusive<i64>,
        key: impl Fn(usize, &Relation) -> Option<Vec<catalog::partition::PartitionJoinKey<'a>>>)
        -> error::Result<Vec<[(BindingId, f32); 2]>> {
        let mut layouts = std::array::from_fn::<_,2,_>(|_| (Oid::INVALID, Vec::new(), Vec::new()));
        for (i, table) in tables.iter().enumerate() {
            if table.is_virtual() || self.binding(table)?.selected.is_some() {
                return Ok(Vec::new());
            }
            let relation = self.resolve(table)?;
            if !relation.is_partitioned() || relation.has_row_security()
                || relation.codec().has_virtual_columns() || relation.leaves().len() < 2
            {
                return Ok(Vec::new());
            }
            let Some(slot) = key(i, &relation)
                else { return Ok(Vec::new()) };
            layouts[i] = (relation.oid(), slot, relation.leaves().iter().map(|l| l.oid()).collect());
        }
        let sides = layouts.each_ref().map(|(oid, slot, leaves)| (*oid, slot.as_slice(), leaves.as_slice()));
        let selected = self.resolver()?.aligned_leaf_slots(sides, keys)?;
        if selected.is_empty() {
            return Ok(Vec::new());
        }
        let left = self.leaf_scans(tables[0])?;
        let right = self.leaf_scans(tables[1])?;
        Ok(selected.into_iter().map(|i| [left[i], right[i]]).collect())
    }

    pub(crate) fn null_scans(&self, table: &BindingId, column: &query::Expr) -> error::Result<Vec<BindingId>> {
        if table.is_virtual() || self.binding(table)?.selected.is_some() { return Ok(vec![]) }
        let relation = self.resolve(table)?;
        if !relation.is_partitioned() || relation.has_row_security() || relation.codec().has_virtual_columns() {
            return Ok(vec![]);
        }
        let Some(indices) = self.resolver()?.scan_subtrees(&relation, &[(column, catalog::partition::Datum::Null)])?
            else { return Ok(vec![]) };
        let mut bindings = self.bindings.borrow_mut();
        Ok(indices.into_iter().map(|slot| {
            let id = BindingId { version: table.version, source: ScanSource::Stored(bindings.len()) };
            bindings.push(Binding { table: relation.clone(), selected: Some(vec![slot]), partition_locks: None });
            id
        }).collect())
    }

    fn leaf_scans(&self, table: &BindingId) -> error::Result<Vec<(BindingId, f32)>> {
        let relation = self.resolve(table)?;
        if !relation.is_partitioned() || relation.has_row_security() {
            return Ok(Vec::new());
        }
        let resolver = self.resolver()?;
        let slots = self.binding(table)?.leaves().map(|(i, leaf)|
            Ok((i, resolver.estimated_rows(leaf.oid())?.unwrap_or(1000.0).max(1.0)))
        ).collect::<error::Result<Vec<_>>>()?;
        if slots.len() < 2 {
            return Ok(Vec::new());
        }
        let mut bindings = self.bindings.borrow_mut();
        Ok(slots.into_iter().map(|(slot, rows)| {
            let id = BindingId { version: table.version, source: ScanSource::Stored(bindings.len()) };
            bindings.push(Binding { table: relation.clone(), selected: Some(vec![slot]), partition_locks: None });
            (id, rows)
        }).collect())
    }

    /// Resolving a relation may wait on a DDL lock. An invalidation during
    /// that wait can also invalidate a negative routine lookup.
    pub(crate) fn needs_rebind<T>(&self, binding: &error::Result<T>) -> error::Result<bool> {
        if binding.as_ref().is_err_and(|error| sql_error::Diagnostic::from_error(error).is_none())
            || self.snapshot.catalog_generation().is_some()
        {
            return Ok(false);
        }
        // Private writes disable cache use even if there was no concurrent
        // DDL. Check the committed generation to avoid retrying on data writes.
        let latest = self.instance.engine().snapshot(None)?;
        Ok(latest.catalog_generation().is_none_or(|version| version > self.snapshot.version()))
    }

    fn check_expansion(&self, relation: &catalog::ResolvedRelation<'_, '_>) -> error::Result<()> {
        if relation.is_system() || !(relation.is_view() || relation.is_foreign_table()) {
            return Ok(());
        }
        let Some(variables::Value::Text(kinds)) = self.settings
            .and_then(|(_, settings)| settings.get(variables::Key::RestrictNonsystemRelationKind))
        else { return Ok(()) };
        let kind = if relation.is_view() { "view" } else { "foreign-table" };
        if kinds.split(',').any(|name| name.trim().trim_matches('"').eq_ignore_ascii_case(kind)) {
            let message = if relation.is_view() {
                format!(r#"access to non-system view "{}" is restricted"#, relation.name().table)
            } else {
                "access to non-system foreign table is restricted".into()
            };
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, message,
            ).into());
        }
        Ok(())
    }

    pub(crate) fn actor(&self) -> error::Result<Oid> {
        match self.settings {
            Some((_, settings)) => Ok(Oid(settings.current_role())),
            None => Ok(self.resolver()?.current_role()?),
        }
    }

    /// Each statement in a WITH list binds its own scans against the same read
    /// view. Only the preceding definitions are visible in the namespace.
    pub(crate) fn with_common<'a>(&'a self, common: &'a [CommonRows]) -> Access<'a> {
        Access {
            memory: self.memory,
            prepared: self.prepared, cursors: self.cursors,
            statement_settings: self.statement_settings,
            statement: self.statement,
            common, transition_tables: self.transition_tables, bindings: Default::default(), settings: self.settings,
            path: self.path, owner: self.owner, reads: self.reads,
            instance: self.instance, snapshot: self.snapshot.clone(),
        }
    }

    pub fn resolver(&self) -> error::Result<catalog::Resolver<'_, '_>> {
        let mut resolver = self.instance.catalog()?.resolver(&self.snapshot).with_search_path(self.path);
        if let Some(variables::Value::Text(style)) = self.settings.and_then(|(_, s)| s.get(variables::Key::DateStyle)) {
            resolver = resolver.with_date_style(style);
        }
        if self.settings.is_some() {
            resolver = resolver.with_literal_output(self);
        }
        Ok(resolver)
    }

    pub fn bind(&self, table: Relation) -> BindingId {
        let mut bindings = self.bindings.borrow_mut();
        let id = BindingId { version: table.version(), source: ScanSource::Stored(bindings.len()) };
        bindings.push(Binding { table, selected: None, partition_locks: None });
        id
    }

    pub fn resolve(&self, version: &BindingId) -> error::Result<Relation> {
        Ok(self.binding(version)?.table.clone())
    }

    pub(crate) fn binding(&self, version: &BindingId) -> error::Result<std::cell::Ref<'_, Binding>> {
        let ScanSource::Stored(slot) = version.source else { return Err(sql_error::invalid_row()) };
        std::cell::Ref::filter_map(self.bindings.borrow(), |bindings|
            bindings.get(slot).filter(|b| b.table.version() == version.version))
            .map_err(|_| sql_error::invalid_row())
    }

    #[cfg(test)]
    pub(crate) fn lookup(
        &self,
        name: catalog::TableName<'_>,
        mode: engine::ObjectLockMode,
    ) -> error::Result<Option<Relation>> {
        self.locked_relation(name, mode, false, |r| Ok(r.open()?))
    }

    pub(crate) fn lock_table(
        &self,
        name: catalog::TableName<'_>,
        mode: engine::ObjectLockMode,
        only: bool,
        nowait: bool,
    ) -> error::Result<()> {
        let tx = self.owner.ok_or_else(crate::diagnostic::no_transaction)?;
        let engine = self.instance.engine();
        let catalog = self.instance.catalog()?;
        let actor = self.actor()?;
        let resolve = || -> error::Result<_> {
            let snapshot = engine.catalog_snapshot(tx)?;
            let table = catalog.resolver(&snapshot).with_search_path(self.path)
                .relation(name)?.ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
            Ok((snapshot.version(), table.lock_targets(actor, mode, only)?))
        };
        let (mut version, mut targets) = resolve()?;
        loop {
            for &id in &targets {
                catalog.lock_relation(&engine.catalog_transaction(tx), id, mode, nowait)?;
            }
            // An ACL, name or inheritance link may have changed while waiting.
            if engine.catalog_snapshot(tx)?.version() == version {
                return Ok(());
            }
            let (latest, current) = resolve()?;
            if current == targets {
                return Ok(());
            }
            version = latest;
            targets = current;
        }
    }

    fn read_relation<T>(
        &self,
        name: catalog::TableName<'_>,
        read: impl FnOnce(catalog::ResolvedRelation<'_, '_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.locked_relation(name, engine::ObjectLockMode::AccessShare, false, read)?
            .ok_or_else(|| crate::diagnostic::missing_relation(name.table))
    }

    fn locked_relation<T>(
        &self,
        name: catalog::TableName<'_>,
        mode: engine::ObjectLockMode,
        nowait: bool,
        read: impl FnOnce(catalog::ResolvedRelation<'_, '_>) -> error::Result<T>,
    ) -> error::Result<Option<T>> {
        self.with_locked_snapshot(name, mode, nowait, |r, _| read(r))
    }

    fn with_locked_snapshot<T>(
        &self,
        name: catalog::TableName<'_>,
        mode: engine::ObjectLockMode,
        nowait: bool,
        read: impl FnOnce(catalog::ResolvedRelation<'_, '_>, &Snapshot) -> error::Result<T>,
    ) -> error::Result<Option<T>> {
        let engine = self.instance.engine();
        let catalog = self.instance.catalog()?;
        let path = self.path;
        let Some(tx) = self.owner else {
            let table = catalog
                .resolver(&self.snapshot)
                .with_search_path(path)
                .relation(name)?;
            if let (Some(reads), Some(table)) = (self.reads, &table) {
                let mut reads = reads.borrow_mut();
                for oid in table.parent_oids()? {
                    reads.record(catalog, oid)?;
                }
                reads.record(catalog, table.oid())?;
            }
            return table.map(|r| read(r, &self.snapshot)).transpose();
        };
        let mut snapshot = engine.catalog_snapshot(tx)?;
        loop {
            let Some(table) = catalog
                .resolver(&snapshot)
                .with_search_path(path)
                .relation(name)?
            else {
                return Ok(None);
            };
            let ancestors = table.parent_oids()?;
            for &parent in &ancestors {
                catalog.lock_relation(&engine.catalog_transaction(tx), parent, mode, nowait)?;
            }
            catalog.lock_relation(&engine.catalog_transaction(tx), table.oid(), mode, nowait)?;
            let current = engine.catalog_snapshot(tx)?;
            if current.version() == snapshot.version() {
                return read(table, &snapshot).map(Some);
            }
            let latest = catalog
                .resolver(&current)
                .with_search_path(path)
                .relation(name)?;
            let Some(latest) = latest else { return Ok(None) };
            if latest.oid() == table.oid() && latest.parent_oids()? == ancestors {
                return read(latest, &current).map(Some);
            }
            snapshot = current;
        }
    }

    pub(crate) fn cached_table(
        &self,
        name: catalog::TableName<'_>,
    ) -> error::Result<Option<Relation>> {
        Ok(self
            .locked_relation(name, engine::ObjectLockMode::AccessShare, false, |r| {
                // Point plans only store a relation version. Rebind the
                // projection and predicate when grants are column-specific.
                if r.policy_actor(self.actor()?, None)?.is_some() || r.is_view() || r.is_materialized_view() || r.is_partitioned_table() || r.has_ordinary_children()?
                    || r.column_access(self.actor()?, None, Privileges::SELECT, false)?.is_some()
                {
                    Ok(None)
                } else {
                    Ok(Some(r.open_for_scan()?))
                }
            })?
            .flatten())
    }

    /// Recheck a stored action's identity and authorize its target under
    /// the rule owner. A view uses the existing view privilege chain.
    pub(crate) fn action_table(&self, action: &catalog::RuleAction) -> error::Result<WriteTable<BindingId>> {
        let target = &action.target;
        let name = catalog::TableName { schema: &target.schema, table: &target.name };
        self.locked_relation(name, engine::ObjectLockMode::RowExclusive, false, |relation| {
            if relation.oid() != target.oid {
                return Err(engine::TransactionError::Outcome(error::transaction::Failure::StaleSchema).into());
            }
            let actor = if target.view.is_some() { self.actor()? } else { target.owner };
            let kind = action.statement.kind();
            let rights = views::privilege(&kind);
            let access = relation.column_access(actor, target.view, rights, true)?;
            let policy = relation.policy_actor(actor, target.view)?;
            let table = self.resolver()?.secure_write(relation.open_for_write(self.path)?, policy, rights)?;
            // A single physical action can target an inheritance parent
            // explicitly, but cannot silently omit its children.
            if table.is_system() || action.only && table.is_partitioned()
                || kind != crate::WriteKind::Insert && !action.only && relation.has_ordinary_children()?
            {
                return Err(sql_error::unsupported());
            }
            Ok(WriteTable {
                via_view: true, base_reads: None, views: Vec::new(), access, update_actions: Vec::new(),
                virtuals: table.virtual_columns().clone(), columns: write_columns(&table),
                catalog: table.metadata(), handle: crate::write::ModifyTarget::Table(self.bind(table)),
            })
        })?.ok_or_else(|| crate::diagnostic::missing_relation(name.table))
    }

    pub(crate) fn rule_target(&self, target: &catalog::RuleTarget, delete: bool) -> error::Result<Relation> {
        let name = catalog::TableName { schema: &target.schema, table: &target.table };
        self.locked_relation(name, engine::ObjectLockMode::RowExclusive, false, |relation| {
            if relation.oid() != target.oid {
                return Err(catalog::Error::InvalidCatalog.into());
            }
            if delete { relation.authorize(target.owner, None, Privileges::SELECT)?; }
            relation.authorize(target.owner, None, if delete { Privileges::DELETE } else { Privileges::INSERT })?;
            let actor = relation.policy_actor(target.owner, None)?;
            let table = self.resolver()?.secure_write(relation.open_for_write(self.path)?, actor, if delete { Privileges::DELETE } else { Privileges::INSERT })?;
            if table.has_rules {
                return Err(sql_error::unsupported());
            }
            Ok(table)
        })?.ok_or_else(|| crate::diagnostic::missing_relation(name.table))
    }

    pub(crate) fn table(&self, source: TableReference<'_>) -> error::Result<Relation> {
        self.open_table(source, false)
    }

    pub(crate) fn positioned_table(&self, source: TableReference<'_>) -> error::Result<Relation> {
        self.open_table(source, true)
    }

    fn open_table(&self, source: TableReference<'_>, positioned: bool) -> error::Result<Relation> {
        self.read_relation(table_name(source)?, |r| {
            r.authorize(self.actor()?, None, Privileges::SELECT)?;
            if positioned && r.is_view() {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "WHERE CURRENT OF on a view is not implemented").into());
            }
            require_populated(&r)?;
            if positioned { Ok(r.open_for_scan()?) } else { Ok(r.open()?) }
        })
    }

    pub(crate) fn check_copy_freeze(&self, source: TableReference<'_>) -> error::Result<()> {
        self.read_relation(table_name(source)?, |r| {
            let kind = if r.is_partitioned_table() { "partitioned" } else if r.is_foreign_table() {
                "foreign"
            } else {
                return Ok(());
            };
            Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot perform COPY FREEZE on a {kind} table")).into())
        })
    }

    pub(crate) fn copy_source(
        &self, source: TableReference<'_>,
    ) -> error::Result<(Relation, Option<catalog::ColumnAccess>)> {
        self.read_relation(table_name(source)?, |r| {
            let access = r.column_access(self.actor()?, None, Privileges::SELECT, false)?;
            if r.is_view() {
                let mut error = sql_error::Diagnostic::error(sql_error::SqlState::WRONG_OBJECT_TYPE,
                    format!(r#"cannot copy from view "{}""#, r.name().table));
                error.hint = Some("Try the COPY (SELECT ...) TO variant.".into());
                return Err(error.into());
            }
            if r.is_materialized_view() && !r.is_populated() {
                let mut error = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    format!(r#"cannot copy from unpopulated materialized view "{}""#, r.name().table));
                error.hint = Some("Use the REFRESH MATERIALIZED VIEW command.".into());
                return Err(error.into());
            }
            require_populated(&r)?;
            Ok((self.resolver()?.secure_rows(r.open()?, r.policy_actor(self.actor()?, None)?)?, access))
        })
    }

    /// Inherited DML checks the named parent. Its physical children are
    /// rebound only to account for different slot orders and column IDs.
    pub(crate) fn inherited_write(
        &self, source: TableReference<'_>,
    ) -> error::Result<WriteTable<BindingId>> {
        self.open_write(source, None, None, None, crate::write::ViewCommand::Ordinary, None)
    }

    pub(crate) fn write_target(
        &self,
        source: TableReference<'_>,
        kind: &crate::WriteKind,
        descendants: Option<&mut Vec<Relation>>,
    ) -> error::Result<WriteTable<BindingId>> {
        self.open_write(source, Some(kind), descendants, None, crate::write::ViewCommand::Ordinary, None)
    }

    pub(crate) fn planned_target(
        &self, source: TableReference<'_>, kind: &crate::WriteKind, command: crate::write::ViewCommand,
        family: &mut Vec<Relation>, planning: Option<&mut Vec<std::time::Duration>>,
    ) -> error::Result<WriteTable<BindingId>> {
        self.open_write(source, Some(kind), Some(family), None, command, planning)
    }

    pub(crate) fn action_target(
        &self, source: TableReference<'_>, kind: &crate::WriteKind, command: crate::write::ViewCommand,
    ) -> error::Result<WriteTable<BindingId>> {
        self.open_write(source, Some(kind), None, None, command, None)
    }

    pub(crate) fn conflict_read(
        &self, source: TableReference<'_>, lock: bool,
    ) -> error::Result<WriteTable<BindingId>> {
        let required = if lock { Privileges::SELECT.union(Privileges::UPDATE) } else { Privileges::SELECT };
        self.open_write(source, Some(&crate::WriteKind::Delete), None, Some(required), crate::write::ViewCommand::Conflict, None)
    }

    fn catalog_update(&self, table: Oid, kind: &crate::WriteKind) -> bool {
        table == catalog::RELATION_CATALOG && matches!(kind, crate::WriteKind::Update)
            && self.settings.is_some_and(|(_, settings)| settings.superuser())
    }

    fn open_write(
        &self,
        source: TableReference<'_>,
        kind: Option<&crate::WriteKind>,
        descendants: Option<&mut Vec<Relation>>,
        rights: Option<Privileges>,
        command: crate::write::ViewCommand,
        planning: Option<&mut Vec<std::time::Duration>>,
    ) -> error::Result<WriteTable<BindingId>> {
        let name = table_name(source)?;
        if source.schema.is_none() && self.transition_tables.iter().any(|t| t.name == source.name) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                format!(r#"relation "{}" cannot be the target of a modifying statement"#, name.table),
            ).into());
        }
        // Read-only binding only needs to pin the definition. The executor
        // limits writes to this session's private temporary relations.
        let mode = if self.owner.is_some_and(|tx| tx.is_read_only()) {
            engine::ObjectLockMode::AccessShare
        } else {
            engine::ObjectLockMode::RowExclusive
        };
        let insert = matches!(kind, Some(crate::WriteKind::Insert));
        let mut access = None;
        let mut base_reads = None;
        let mut actions = Vec::new();
        let mut views = Vec::new();
        let (table, projection) = self.locked_relation(name, mode, false, |relation| {
            self.check_expansion(&relation)?;
            if relation.is_materialized_view() {
                if command == crate::write::ViewCommand::Merge {
                    let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        format!(r#"cannot execute MERGE on relation "{}""#, name.table));
                    report.detail = Some("This operation is not supported for materialized views.".into());
                    return Err(report.into());
                }
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::WRONG_OBJECT_TYPE,
                    format!(r#"cannot change materialized view "{}""#, name.table),
                ).into());
            }
            if command == crate::write::ViewCommand::Merge && relation.has_write_rules()? {
                return Err(views::merge_rules(name.table));
            }
            if let Some(kind) = kind {
                access = relation.column_access(self.actor()?, None, rights.unwrap_or_else(|| views::privilege(kind)), true)?;
            }
            if insert && command != crate::write::ViewCommand::Copy && relation.recursive_insert_rule()? {
                return Err(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_OBJECT_DEFINITION,
                    format!(r#"infinite recursion detected in rules for relation "{}""#, name.table),
                ).into());
            }
            if let Some(kind) = kind.filter(|_| relation.is_view()) {
                let schema = relation.name().schema.as_bytes().to_vec();
                if insert && command != crate::write::ViewCommand::Copy {
                    if let Some(rule) = relation.insert_projection()? {
                        let target = catalog::TableName { schema: &rule.schema, table: &rule.name };
                        let dest = self.locked_relation(target, mode, false, |r| {
                            r.authorize(self.actor()?, Some(relation.oid()), Privileges::INSERT)?;
                            let actor = r.policy_actor(self.actor()?, Some(relation.oid()))?;
                            Ok(self.resolver()?.secure_write(r.open_for_write(self.path)?, actor, Privileges::INSERT)?)
                        })?
                            .filter(|r| r.oid() == rule.target).ok_or(
                                engine::TransactionError::Outcome(error::transaction::Failure::StaleSchema)
                            )?;
                        return Ok((ModifyTarget::Table(dest), Some((schema, rule.columns))));
                    }
                }
                let route = self.writable_view(relation, kind, rights.unwrap_or_else(|| views::privilege(kind)), command, 0, planning)?;
                if let Some(children) = descendants {
                    children.extend(route.children);
                } else if !route.children.is_empty() {
                    return Err(sql_error::unsupported());
                }
                base_reads = route.base_reads;
                views = route.views;
                actions = route.actions;
                return Ok((route.base, None));
            }
            if !insert && relation.has_ordinary_children()? {
                if let Some(children) = descendants {
                    let family = relation.open_for_scan()?;
                    children.extend(family.leaves().iter().skip(1).cloned());
                }
            }
            let actor = relation.policy_actor(self.actor()?, None)?;
            Ok((ModifyTarget::Table(self.resolver()?.secure_write(relation.open_for_write(self.path)?, actor, kind.map(views::privilege).unwrap_or_default())?), None))
        })?
            .ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
        let table = match table {
            ModifyTarget::Table(table) => table,
            ModifyTarget::View(target) => {
                let columns = target.metadata.columns.iter().zip(target.defaults.iter().cloned()).map(|(column, expr)| {
                    WriteColumn {
                        key_position: None,
                        id: column.id,
                        sql_type: column.column_type.sql_type.clone(),
                        default: match expr {
                            Some(value) => ColumnDefault::Expression { value, program: Default::default() },
                            None => ColumnDefault::Constant(values::ScalarValue::NULL),
                        },
                    }
                }).collect();
                return Ok(WriteTable {
                    via_view: !views.is_empty(), base_reads, views, access, update_actions: actions,
                    virtuals: Default::default(), catalog: target.metadata.clone(),
                    handle: ModifyTarget::View(target), columns,
                });
            }
        };
        if table.is_system() && !kind.is_some_and(|k| self.catalog_update(table.oid(), k))
            && !(table.oid() == Oid(2608)
            && matches!(kind, Some(crate::WriteKind::Delete))
            && self.settings.is_some_and(|(_, settings)| settings.superuser()))
        {
            return Err(sql_error::unsupported());
        }
        let mut columns = write_columns(&table);
        let mut catalog = table.metadata();
        let via_view = projection.is_some() || !views.is_empty();
        if let Some((schema, fields)) = projection {
            catalog.schema = schema;
            let mut visible = Vec::with_capacity(fields.len());
            for field in fields {
                let mut attr = catalog.columns.iter().find(|c| c.id == field.target_id)
                    .ok_or(catalog::Error::InvalidCatalog)?.clone();
                attr.name = field.name.into_bytes();
                visible.push(attr);
                let dest = columns.iter_mut().find(|c| c.id == field.target_id)
                    .ok_or(catalog::Error::InvalidCatalog)?;
                // NEW in an explicit rule starts at NULL.
                dest.default = match field.default {
                    Some(value) => ColumnDefault::Expression {
                        value: value.into(), program: Default::default(),
                    },
                    None => ColumnDefault::Constant(values::ScalarValue::NULL),
                };
            }
            if let Some(access) = &mut access {
                access.project(visible.iter().map(|c| c.id));
            }
            catalog.columns = visible;
        } else if !via_view && table.has_rowid() {
            let mut column = table.codec().columns()[0].clone();
            column.name = catalog::ROWID_NAME.as_bytes().to_vec();
            catalog.columns.push(column);
        }
        Ok(WriteTable {
            via_view,
            base_reads,
            views,
            access,
            virtuals: table.virtual_columns().clone(),
            catalog,
            handle: ModifyTarget::Table(self.bind(table)),
            update_actions: actions,
            columns,
        })
    }
}

pub(crate) fn write_columns(table: &Relation) -> Vec<WriteColumn> {
    table
        .codec()
        .columns()
        .iter()
        .enumerate()
        .map(|(slot, column)| WriteColumn {
            key_position: if table.is_partitioned() || table.has_descendants() { None } else {
                table.codec().primary_slots().iter().position(|&key| key == slot)
            },
            id: column.id,
            sql_type:column.column_type.sql_type.clone(),
            default: match table.default_expression(slot) {
                None if let Some((always, _)) = table.identity_sequence(slot) => {
                    ColumnDefault::Identity { always }
                }
                Some(value) => ColumnDefault::Expression {
                    value,
                    program: Default::default(),
                },
                None => table
                    .codec()
                    .default_value(slot)
                    .cloned()
                    .map_or(ColumnDefault::Absent, ColumnDefault::Constant),
            },
        })
        .collect()
}

pub(crate) fn view_metadata(r: &catalog::ResolvedRelation<'_, '_>) -> error::Result<catalog_types::Table> {
    let mut columns = Vec::new();
    for (slot, (name, logical)) in r.view_columns()?.into_iter().enumerate() {
        columns.push(catalog_types::Column {
            width: catalog_types::ColumnWidth::Default,
            id: slot as u64 + 1,
            name: name.into_bytes(),
            visibility: catalog_types::ColumnVisibility::Visible,
            not_null_for_read: false,
            auto_increment: false,
            generated: false,
            column_type: binding::column_type(logical, true)?,
        });
    }
    Ok(catalog_types::Table {
        id: r.oid(),
        schema: r.name().schema.as_bytes().to_vec(),
        version: r.revision()?,
        columns,
    })
}

pub(crate) enum Source {
    Stored(catalog::ScanSource, Snapshot, Option<Oid>),
    Virtual(catalog::RelationVersion, VirtualSource),
    Common(catalog::RelationVersion, usize),
}

impl ReadCatalog for &Access<'_> {
    fn languages(&self) -> crate::LanguageRegistry { self.instance.languages }

    type Metadata = Source;
    type Table = BindingId;
    type Index = Oid;

    fn lookup_source(&mut self, source: TableReference<'_>, checks: &mut crate::select::ColumnChecks) -> error::Result<Option<ReadSource<Source>>> {
        if source.schema.is_none() {
            if let Some((slot, entry)) = self.common.iter().chain(self.transition_tables).enumerate().find(|(_, c)| c.name == source.name) {
                if checks.definition && slot >= self.common.len() {
                    return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        format!(r#"transition table "{}" cannot be referenced in a persistent object"#,
                            std::str::from_utf8(&entry.name)?)).into());
                }
                return Ok(Some(ReadSource::Base(common_table(slot, entry)?)));
            }
        }
        let name = table_name(source)?;
        self.with_locked_snapshot(name, engine::ObjectLockMode::AccessShare, false, |r, snapshot| {
            self.check_expansion(&r)?;
            checks.add(&r, self.actor()?, None)?;
            if let Some(view) = VirtualSource::resolve(&r) {
                return Ok(ReadSource::Base(virtual_table(&r, view)?));
            }
            if !r.is_view() {
                return Ok(ReadSource::Base(base_table(r, snapshot, self.actor()?, None)?));
            }
            Ok(ReadSource::View(view_metadata(&r)?))
        })
    }

    fn stored_source(
        &mut self,
        reference: &query::RelationRef<'_>,
        via: Option<Oid>,
        checks: &mut crate::select::ColumnChecks,
    ) -> error::Result<ReadSource<Source, Box<query::Query<'static>>>> {
        let name = table_name(TableReference {
            schema: Some(&reference.schema),
            name: &reference.name,
        })?;
        self.with_locked_snapshot(name, engine::ObjectLockMode::AccessShare, false, |r, snapshot| {
            self.check_expansion(&r)?;
            checks.add(&r, self.actor()?, via)?;
            if r.oid() != reference.id || r.revision()? != reference.version {
                return Err(
                    catalog::Error::Transaction(error::transaction::Failure::StaleSchema)
                    .into(),
                );
            }
            if let Some(view) = VirtualSource::resolve(&r) {
                Ok(ReadSource::Base(virtual_table(&r, view)?))
            } else if r.is_view() {
                let query = r.view_query()?;
                let resolver = self.resolver()?;
                for oid in query.called_functions() {
                    resolver.require_execute(oid)?;
                }
                Ok(ReadSource::View(Box::new(query)))
            } else {
                Ok(ReadSource::Base(base_table(r, snapshot, self.actor()?, via)?))
            }
        })?.ok_or_else(|| crate::diagnostic::missing_relation(name.table))
    }

    fn is_working_table(&self, table: &BindingId) -> bool {
        table.common_slot().and_then(|slot| self.common.get(slot))
            .is_some_and(|entry| entry.implicit_suffix.is_some())
    }

    fn prepare_scan(&mut self, source: Source, instance: usize, only: bool, filters: &[query::Predicate],
        virtuals: query::VirtualColumns, parameters: ScanParameters<'_>) -> error::Result<BindingId>
    {
        let (source, snapshot, actor) = match source {
            Source::Common(version, slot) => {
                let instance = u32::try_from(instance).map_err(|_| sql_error::invalid_row())?;
                return Ok(BindingId { version, source: ScanSource::Common { slot, instance } });
            }
            Source::Stored(source, snapshot, actor) => (source, snapshot, actor),
            Source::Virtual(version, source) => return Ok(BindingId { version, source: ScanSource::Virtual(source) }),
        };
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        // Description needs the root's columns and permissions, never a leaf binding.
        // Each execution opens its own selection in the current catalog snapshot.
        let only = only || (source.is_partitioned() && matches!(parameters, ScanParameters::Describe));
        let equal = match parameters {
            ScanParameters::Execute(values) if source.is_partitioned() && !only => partition_equalities(filters, values),
            _ => Vec::new(),
        };
        let table = source.open(resolver, only, &equal, virtuals)?;
        let table = resolver.with_search_path(self.path).secure_rows(table, actor)?;
        if table.has_descendants() {
            // An ordinary child can be altered independently of the parent.
            // Lock only descendants actually included in the scan.
            let catalog = self.instance.catalog()?;
            let children = &table.leaves()[1..];
            if let Some(tx) = self.owner {
                for child in children {
                    catalog.lock_relation(&self.instance.engine().catalog_transaction(tx), child.oid(), engine::ObjectLockMode::AccessShare, false)?;
                }
                let current = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = catalog.resolver(&current).with_search_path(self.path);
                for child in children {
                    let name = catalog::TableName { schema: &child.schema_name, table: &child.name };
                    if let Some(latest) = resolver.relation(name)? {
                        if latest.oid() == child.oid() && latest.revision()? == child.version().revision {
                            continue;
                        }
                    }
                    return Err(catalog::Error::Transaction(error::transaction::Failure::StaleSchema).into());
                }
            } else if let Some(reads) = self.reads {
                let mut reads = reads.borrow_mut();
                for child in children {
                    reads.record(catalog, child.oid())?;
                }
            }
        }
        let id = self.bind(table);
        if !only && !filters.is_empty() {
            let ScanSource::Stored(slot) = id.source else { unreachable!() };
            let binding = &mut self.bindings.borrow_mut()[slot];
            if !binding.table.is_partitioned() {
                exclusion::restrict(self, binding, filters)?;
            }
        }
        Ok(id)
    }

    fn partition_lock_columns(&self, id: &BindingId) -> error::Result<Option<Vec<u64>>> {
        let ScanSource::Stored(slot) = id.source else { return Ok(None) };
        let mut bindings = self.bindings.borrow_mut();
        let binding = bindings.get_mut(slot).ok_or_else(sql_error::invalid_row)?;
        if !binding.table.is_partitioned()
            && !(binding.table.has_descendants() && binding.table.has_rowid())
        {
            return Ok(None);
        }
        let (columns, locks) = PartitionLocks::build(&binding.table)?;
        binding.partition_locks = Some(std::sync::Arc::new(locks));
        Ok(Some(columns))
    }

    fn require_base_storage(&mut self, _: &BindingId) -> error::Result<()> {
        Ok(())
    }
    fn fulltext_indexes(&mut self, _: &BindingId) -> error::Result<Vec<FulltextIndex>> {
        Ok(Vec::new())
    }
    fn full_bitmap_index(&self, table: &BindingId) -> error::Result<Option<Oid>> {
        // A path without index restrictions can enter the bitmap path
        // set through an index-only candidate, even if plain index scans
        // are disabled. It must be able to supply the full base row.
        if table.is_virtual() || self.settings.is_some_and(|(_,s)|
            !s.boolean(variables::Key::EnableBitmapscan) || !s.boolean(variables::Key::EnableIndexonlyscan)) {
            return Ok(None);
        }
        let relation = self.resolve(table)?;
        if relation.has_descendants() || relation.is_partitioned() || relation.has_row_security() {
            return Ok(None);
        }
        for index in relation.indexes().iter().filter(|i| !i.partial) {
            let target = relation.index_target(index.oid)?;
            if !target.unique && matches!(target.encoding, row_store::IndexEncoding::Signed | row_store::IndexEncoding::Tuple)
                && relation.codec().columns().iter()
                    .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
                    .all(|c| c.id == target.column) {
                return Ok(Some(index.oid));
            }
        }
        Ok(None)
    }

    fn bitmap_key(&self, table: &BindingId, key: u64, range: bool) -> error::Result<Option<Oid>> {
        if table.is_virtual() || self.settings.is_some_and(|(_, s)| !s.boolean(variables::Key::EnableBitmapscan)) {
            return Ok(None);
        }
        let binding = self.binding(table)?;
        let mut leaves = binding.leaves();
        let Some((_, relation)) = leaves.next() else { return Ok(None) };
        if binding.table.has_descendants() || binding.table.has_row_security() || leaves.next().is_some()
            || (binding.table.is_partitioned() && binding.selected.is_none()) {
            return Ok(None);
        }
        let key = relation.leaf_ids(&[key])?[0];
        for index in relation.indexes().iter().filter(|i| !i.partial && i.column == key) {
            let target = relation.index_target(index.oid)?;
            if target.tablet != relation.leaf()?.base.tablet &&
                (target.encoding == row_store::IndexEncoding::Signed
                || (!range && tuple::default_prefix(target, relation.codec(), key))) {
                return Ok(Some(index.oid));
            }
        }
        Ok(None)
    }

    fn covering_index(&self, table: &BindingId, keys: &[u64], required: &[u64])
        -> error::Result<Option<optimizer::physical_planner::OrderedIndex<Oid>>> {
        tuple::ordered_index(self, table, keys, required, tuple::IndexUse::Ordered)
    }
    fn strict_point_index(&self, table: &BindingId, key: u64)
        -> error::Result<Option<optimizer::physical_planner::OrderedIndex<Oid>>> {
        tuple::ordered_index(self, table, &[key], &[key], tuple::IndexUse::StrictPoint)
    }
    fn required_input(&self, table: &BindingId, slot: usize) -> error::Result<bool> {
        if table.is_virtual() { return Ok(false); }
        let relation = self.resolve(table)?;
        Ok(!relation.has_descendants() && !relation.is_partitioned() && !relation.codec().has_virtual_columns()
            && relation.codec().columns().get(slot).is_some_and(|column| column.not_null_for_read))
    }
    fn record_equality_index(&self, table: &BindingId, slot: usize)
        -> error::Result<Option<(Oid, Vec<sql_types::SqlType>)>> {
        if table.is_virtual() || self.settings.is_some_and(|(_, s)|
            !s.boolean(variables::Key::EnableIndexscan) || !s.boolean(variables::Key::EnableIndexonlyscan))
        {
            return Ok(None);
        }
        let relation = self.resolve(table)?;
        // Integer fields have a canonical stored spelling, including NULL
        // markers. Numeric scale and collatable fields need typed comparison.
        let Some((_, fields)) = relation.record_fields().iter().find(|(i, _)| *i == slot) else {
            return Ok(None);
        };
        if relation.has_row_security() || relation.has_descendants() || relation.is_partitioned()
            || fields.is_empty() || !fields.iter().all(|ty|
                matches!(ty.builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8))) {
            return Ok(None);
        }
        for index in relation.indexes().iter().filter(|i| !i.partial) {
            if relation.index_target(index.oid)?.record_column_key(relation.codec())
                .is_some_and(|key| key.slots() == [slot]) {
                return Ok(Some((index.oid, fields.clone())));
            }
        }
        Ok(None)
    }

    fn partial_join_index(&self, table: &BindingId, key: u64, filters: &[query::Predicate])
        -> error::Result<Option<(Oid, physical_plan::IndexSearch)>> {
        tuple::partial_join(self, table, key, filters)
    }

    fn positive_key_index(&self, table: &BindingId, slot: usize) -> error::Result<Option<Oid>> {
        if table.is_virtual() || self.settings.is_some_and(|(_, s)|
            !s.boolean(variables::Key::EnableIndexscan) || !s.boolean(variables::Key::EnableIndexonlyscan))
        {
            return Ok(None);
        }
        let relation = self.resolve(table)?;
        let codec = relation.codec();
        if relation.has_row_security() || relation.has_descendants() || relation.is_partitioned()
            || codec.has_virtual_columns() {
            return Ok(None);
        }
        let Some(key) = codec.columns().get(slot) else { return Ok(None) };
        // Compare heap tuple width with a locator and signed key, allowing
        // for index page overhead and the cost of decoding both values.
        let bytes: i32 = codec.columns().iter().map(|c| {
            let width = c.column_type.sql_type.oid().len_bytes();
            if width > 0 { i32::from(width) } else { 32 }
        }).sum();
        if bytes + 28 < 3 * 24 && self.settings.is_none_or(|(_, s)| s.boolean(variables::Key::EnableSeqscan)) {
            return Ok(None);
        }
        for index in relation.indexes().iter().rev().filter(|i| !i.partial) {
            let target = relation.index_target(index.oid)?;
            if target.column == key.id && target.encoding == row_store::IndexEncoding::Signed {
                return Ok(Some(index.oid));
            }
        }
        Ok(None)
    }

    fn covering_scans_enabled(&self) -> bool {
        self.settings.is_some_and(|(_, s)| s.boolean(variables::Key::EnableIndexonlyscan))
    }

    fn stored_column(&self, table: &BindingId, slot: usize) -> error::Result<Option<u64>> {
        if table.is_virtual() { return Ok(None); }
        Ok(self.resolve(table)?.codec().columns().get(slot).map(|column| column.id))
    }

    fn complete_parent(&self, leaves: &[&BindingId]) -> error::Result<Option<BindingId>> {
        let Some(first) = leaves.first() else { return Ok(None) };
        if leaves.iter().any(|leaf| leaf.is_virtual() || leaf.version != first.version) {
            return Ok(None);
        }
        let table = self.resolve(first)?;
        if !table.is_partitioned() || table.leaves().len() != leaves.len() { return Ok(None); }
        for (slot, leaf) in leaves.iter().enumerate() {
            let binding = self.binding(leaf)?;
            if binding.table.oid() != table.oid() || binding.selected.as_deref() != Some(&[slot][..]) {
                return Ok(None);
            }
        }
        Ok(Some(self.bind(table)))
    }

    fn leaf_covering_index(&self, table: &BindingId, keys: &[u64])
        -> error::Result<Option<optimizer::physical_planner::OrderedIndex<Oid>>> {
        tuple::ordered_index(self, table, keys, keys, tuple::IndexUse::Leaf)
    }

    fn leaf_key(&self, table: &BindingId, column: u64)
        -> error::Result<(Option<f32>, Option<Oid>)> {
        let binding = self.binding(table)?;
        let mut leaves = binding.leaves();
        let Some((_, leaf)) = leaves.next() else { return Ok((None, None)) };
        if leaves.next().is_some() || !binding.table.codec().columns().iter().any(|c| c.id == column) {
            return Ok((None, None));
        }
        let id = leaf.leaf_ids(&[column])?[0];
        let distinct = self.resolver()?.estimated_join_keys(leaf.oid(), id)?;
        for index in leaf.indexes().iter().filter(|i| !i.partial) {
            let target = leaf.index_target(index.oid)?;
            if target.column == id && target.encoding == row_store::IndexEncoding::Signed {
                return Ok((distinct, Some(index.oid)));
            }
        }
        Ok((distinct, None))
    }

    fn leaf_frequencies(&self, table: &BindingId, column: u64) -> error::Result<Vec<(i64, f32)>> {
        let binding = self.binding(table)?;
        let mut leaves = binding.leaves();
        let Some((_, leaf)) = leaves.next() else { return Ok(vec![]) };
        if leaves.next().is_some() {return Ok(vec![])}
        Ok(self.resolver()?.integer_frequencies(leaf.oid(), leaf.leaf_ids(&[column])?[0])?)
    }

    fn leaf_fraction(&self, table: &BindingId, column: u64, ranges: &[(i64,i64)])
        -> error::Result<Option<f32>> {
        use sql_types::postgres::Comparison;
        let binding = self.binding(table)?;
        let mut leaves = binding.leaves();
        let Some((_, leaf)) = leaves.next() else { return Ok(None) };
        if leaves.next().is_some() { return Ok(None); }
        let id = leaf.leaf_ids(&[column])?[0];
        let resolver = self.resolver()?;
        let mut fraction = 0.;
        for &(lo, hi) in ranges {
            let Some(end) = resolver.integer_range_fraction(leaf.oid(), id, hi, Comparison::Le)?
                else { return Ok(None) };
            let Some(start) = resolver.integer_range_fraction(leaf.oid(), id, lo, Comparison::Lt)?
                else { return Ok(None) };
            fraction += (end - start).max(0.);
        }
        Ok(Some(fraction.min(1.) as f32))
    }
    fn partition_slot(&self, table: &BindingId) -> error::Result<Option<usize>> {
        Ok(match self.binding(table)?.selected.as_deref() {
            Some([slot]) => Some(*slot),
            _ => None,
        })
    }
    fn join_subtrees(&self, tables: [&BindingId; 2], keys: &[[u64; 2]],
        filters: [&[query::Predicate]; 2], bounds: Option<query::PartitionJoinBounds>) -> error::Result<Vec<[Vec<(BindingId, f32)>; 2]>> {
        for t in tables {
            if t.is_virtual() || self.binding(t)?.selected.is_some() {
                return Ok(vec![]);
            }
        }
        let inputs = [self.resolve(tables[0])?, self.resolve(tables[1])?];
        if inputs.iter().any(|t| !t.is_partitioned() || t.has_row_security()
            || t.codec().has_virtual_columns() || t.leaves().len() < 2) {
            return Ok(vec![]);
        }
        let slot = |side: usize, id| inputs[side].codec().columns().iter().position(|c| c.id == id);
        let Some(keys) = keys.iter().map(|[a,b]| Some([slot(0,*a)?,slot(1,*b)?]))
            .collect::<Option<Vec<_>>>() else { return Ok(vec![]) };
        let terms = filters.map(|tests| partition_equalities(tests, &[]));
        let choices = filters.map(partition_choices);
        let groups = self.resolver()?.join_subtrees(inputs.each_ref(), &keys,
            terms.each_ref().map(Vec::as_slice), choices.each_ref().map(Vec::as_slice), bounds)?;
        if groups.is_empty() { return Ok(vec![]) }
        let scans = [self.leaf_scans(tables[0])?,self.leaf_scans(tables[1])?];
        Ok(groups.into_iter().map(|pair| std::array::from_fn(|i|
            pair[i].iter().map(|&j| scans[i][j]).collect())).collect())
    }

    fn aligned_partitions(&self, tables: [&BindingId; 2], columns: [u64; 2],
        keys: std::ops::RangeInclusive<i64>)
        -> error::Result<Vec<[(BindingId, f32); 2]>> {
        self.aligned_scans(tables, keys, |i, relation| {
            relation.codec().columns().iter().position(|c| c.id == columns[i])
                .map(|s| vec![catalog::partition::PartitionJoinKey::Slot(s)])
        })
    }

    fn expression_partitions(&self, tables: [&BindingId; 2], expressions: &[[&query::Expr; 2]])
        -> error::Result<Vec<[(BindingId, f32); 2]>> {
        use catalog::partition::PartitionJoinKey;
        self.aligned_scans(tables, i64::MIN..=i64::MAX, |i, relation| {
            expressions.iter().map(|pair| match pair[i] {
                query::Expr::Column(query::ColumnRef::Column(var)) => {
                    let id = var.catalog_id()?.0;
                    relation.codec().columns().iter().position(|c| c.id == id).map(PartitionJoinKey::Slot)
                }
                expr => Some(PartitionJoinKey::Expression(expr)),
            }).collect()
        })
    }

    fn join_partitions(&self, tables: [&BindingId; 3], columns: [u64; 3], separate: bool)
        -> error::Result<Vec<optimizer::physical_planner::JoinPartition<BindingId, Oid>>> {
        use variables::Key;
        let table = tables[0];
        if !self.settings.is_some_and(|(_, s)| s.boolean(Key::EnablePartitionwiseJoin)
            && s.boolean(Key::EnableIndexscan) && s.boolean(Key::EnableIndexonlyscan))
            || tables.iter().any(|t| t.is_virtual() || t.version != table.version)
            || columns.iter().any(|&id| id != columns[0])
        {
            return Ok(Vec::new());
        }
        for t in tables {
            if self.binding(t)?.selected.is_some() { return Ok(Vec::new()); }
        }
        let relation = self.resolve(table)?;
        if !relation.is_partitioned() || relation.has_row_security() || relation.codec().has_virtual_columns() {
            return Ok(Vec::new());
        }
        let Some(slot) = relation.codec().columns().iter().position(|c| c.id == columns[0])
            else { return Ok(Vec::new()) };
        let leaves = relation.leaves();
        let ids = leaves.iter().map(|leaf| leaf.oid()).collect::<Vec<_>>();
        if leaves.len() < 2 || !self.resolver()?.ordered_range_scan(relation.oid(), slot, &ids)? {
            return Ok(Vec::new());
        }
        let mut indexes = Vec::new();
        for leaf in leaves {
            let id = leaf.leaf_ids(&columns[..1])?[0];
            let mut selected = None;
            for index in leaf.indexes().iter().filter(|i| !i.partial) {
                let target = leaf.index_target(index.oid)?;
                if target.column == id && !target.unique && target.encoding == row_store::IndexEncoding::Signed {
                    selected = Some(index.oid);
                    break;
                }
            }
            let Some(index) = selected else { return Ok(Vec::new()) };
            indexes.push(index);
        }
        // All three instances read the same snapshot. Only a plan observer
        // needs distinct handles for their aliases and column provenance.
        let instance = |leaf: BindingId| -> error::Result<BindingId> {
            if !separate { return Ok(leaf); }
            let selected = self.binding(&leaf)?.selected.clone();
            let mut bindings = self.bindings.borrow_mut();
            let source = ScanSource::Stored(bindings.len());
            bindings.push(Binding { table: relation.clone(), selected, partition_locks: None });
            Ok(BindingId { source, ..leaf })
        };
        self.leaf_scans(table)?.into_iter().zip(indexes).map(|((leaf, rows), index)| {
            Ok(optimizer::physical_planner::JoinPartition { keys: leaf, left: instance(leaf)?, right: instance(leaf)?,
                key_index: index, left_index: index, right_index: index, rows })
        }).collect()
    }

    fn partition_aggregation_enabled(&self) -> bool {
        self.settings.is_some_and(|(_, settings)| settings.boolean(variables::Key::EnablePartitionwiseAggregate))
    }

    fn partition_parallelism(&self, table: &BindingId, groups: &[Vec<(BindingId,f32)>])
        -> error::Result<Option<optimizer::physical_planner::PartitionParallelism>> {
        use variables::{Key,Value};
        let Some((_, settings)) = self.settings else { return Ok(None) };
        let integer = |key| match settings.get(key) {
            Some(Value::Integer(value)) => *value as usize,
            _ => 0,
        };
        let cost = |key| match settings.get(key) {
            Some(Value::Text(value)) => value.parse::<f32>().unwrap_or(f32::INFINITY),
            _ => f32::INFINITY,
        };
        let workers = integer(Key::MaxParallelWorkersPerGather).min(8);
        if workers == 0 || self.resolve(table)?.is_temporary() { return Ok(None) }
        let mut scan_workers = vec![];
        for (id, rows) in groups.iter().flatten() {
            let binding = self.binding(id)?;
            let Some((_,leaf)) = binding.leaves().next() else { return Ok(None) };
            if leaf.is_temporary() { return Ok(None) }
            let pages = (*rows * (28 + 4 * leaf.codec().layout().len()) as f32 / 8192.).ceil() as usize;
            let mut threshold = integer(Key::MinParallelTableScanSize).max(1);
            let mut count = 0;
            while count < workers && pages >= threshold {
                count += 1;
                threshold = threshold.saturating_mul(3);
            }
            let requested = self.resolver()?.parallel_workers(leaf.oid())?.unwrap_or(count);
            scan_workers.push(if has_heap_locator(leaf) { requested.min(workers) } else { 0 });
        }
        Ok(Some(optimizer::physical_planner::PartitionParallelism {
            workers, setup: cost(Key::ParallelSetupCost), transfer: cost(Key::ParallelTupleCost), scan_workers,
        }))
    }

    fn grouping_partitions(&self, table: &BindingId, keys: &[query::Expr])
        -> error::Result<Option<Vec<Vec<(BindingId, f32)>>>> {
        if table.is_virtual() || !self.partition_aggregation_enabled() || self.binding(table)?.selected.is_some() {
            return Ok(None);
        }
        let relation = self.resolve(table)?;
        if !relation.is_partitioned() || relation.has_row_security() || relation.codec().has_virtual_columns() {
            return Ok(None);
        }
        if relation.leaves().is_empty() { return Ok(Some(vec![])) }
        let groups = self.resolver()?.grouping_partitions(&relation, keys)?;
        if groups.is_empty() || relation.leaves().len() < 2 { return Ok(None) }
        let scans = self.leaf_scans(table)?;
        Ok(Some(groups.into_iter().map(|group| group.into_iter().map(|i| scans[i]).collect()).collect()))
    }
    fn aggregation_partitions(&self, table: &BindingId) -> error::Result<Vec<(BindingId, f32)>> {
        if table.is_virtual() || !self.partition_aggregation_enabled() {
            return Ok(Vec::new());
        }
        self.leaf_scans(table)
    }

    fn probe_partitions(&self, table: &BindingId, probe: &BindingId)
        -> error::Result<Vec<(BindingId, BindingId, f32)>> {
        if table.is_virtual() || probe.is_virtual() {
            return Ok(Vec::new());
        }
        Ok(self.leaf_scans(table)?.into_iter().map(|(leaf, rows)| (leaf, *probe, rows)).collect())
    }

    fn extremum_leaves(&self, table: &BindingId, column: u64)
        -> error::Result<Vec<optimizer::physical_planner::ExtremumPath<BindingId, Oid>>> {
        tuple::extremum_leaves(self, table, column)
    }

    fn ordered_leaves(&self, table: &BindingId, key: &query::Expr)
        -> error::Result<Vec<(BindingId, Option<Oid>)>> {
        tuple::ordered_leaves(self, table, key)
    }

    fn parameter_index(&self, table: &BindingId, key: &query::Expr) -> error::Result<Option<(Oid, usize)>> {
        if table.is_virtual() { return Ok(None); }
        let mut relation = self.resolve(table)?;
        if relation.is_partitioned() && !relation.has_row_security() && key.is_immutable() {
            let binding = self.binding(table)?;
            if binding.selected.is_none() { return Ok(None); }
            let mut leaves = binding.leaves();
            let Some((_, leaf)) = leaves.next() else { return Ok(None) };
            if leaves.next().is_some() || leaf.converts_partition_row() { return Ok(None); }
            relation = leaf.clone();
        }
        if relation.has_row_security() || relation.has_descendants() || relation.is_partitioned() {
            return Ok(None);
        }
        let resolver = self.resolver()?;
        if let query::Expr::Call { function: query::Function::Sql { oid, .. }, .. } = key {
            if resolver.routine_result_and_volatility(*oid)?.1 != sql_types::postgres::routines::Volatility::Immutable {
                return Ok(None);
            }
        } else if !key.is_immutable() { return Ok(None); }
        if let (Some(oid), query::Expr::Column(query::ColumnRef::Column(var))) =
            (relation.primary_index_oid(), key)
        {
            let codec = relation.codec();
            let primary = &codec.columns()[codec.primary_slot()];
            if var.catalog_id() == Some(query::CatalogColumnId(primary.id))
                && row_store::KeyFormat::supports_order(&primary.column_type.sql_type)
            {
                return Ok(Some((oid, 0)));
            }
        }
        let mut fallback = None;
        for index in relation.indexes().iter().filter(|i| !i.partial) {
            let target = relation.index_target(index.oid)?;
            if target.encoding != row_store::IndexEncoding::Tuple { continue; }
            if resolver.single_index_key_matches(index.oid, key)? {
                return Ok(Some((index.oid, 0)));
            }
            if let query::Expr::Column(query::ColumnRef::Column(var)) = key {
                let codec = relation.codec();
                let Some(covering) = target.projected_key(codec, &[]) else { continue };
                if let Some(pos) = covering.slots().iter().position(|&slot|
                    var.catalog_id() == Some(query::CatalogColumnId(codec.columns()[slot].id)))
                {
                    if pos == 0 { return Ok(Some((index.oid, pos))); }
                    fallback = Some((index.oid, pos));
                }
            }
        }
        Ok(fallback)
    }

    fn distinct_index(&self, table: &BindingId, keys: &[u64], required: &[u64])
        -> error::Result<Option<optimizer::physical_planner::OrderedIndex<Oid>>> {
        tuple::ordered_index(self, table, keys, required, tuple::IndexUse::Tuple)
    }

    fn parallel_aggregate_index(&self, table: &BindingId, slot: usize, scan: &mut optimizer::physical_planner::ParallelScan)
        -> error::Result<Option<Oid>> {
        let Some((_, settings)) = self.settings else { return Ok(None) };
        if !settings.boolean(variables::Key::EnableIndexscan)
            || !settings.boolean(variables::Key::EnableIndexonlyscan) { return Ok(None); }
        let relation = self.resolve(table)?;
        let Some(column) = relation.codec().columns().get(slot) else { return Ok(None) };
        let keys = [column.id];
        let Some(index) = tuple::ordered_index(self, table, &keys, &keys, tuple::IndexUse::Ordered)? else { return Ok(None) };
        // A clustered aggregate already reads the base key ranges. Only
        // a secondary scan needs separate splits in the index key domain.
        if index.fetch_heap || relation.primary_index_oid() == Some(index.storage)
            || relation.index_target(index.storage)?.encoding != row_store::IndexEncoding::Signed
        {
            return Ok(None);
        }
        // Prefer the compact covering key for a wide heap. Boundaries
        // must be in the index key domain, not heap locator numbers.
        // Compare a 16-byte key/locator at the default random page
        // cost (4) against a sequential heap read including its header.
        if 24 + self.resolver()?.estimated_payload(relation.oid())? <= 16 * 4 {
            return Ok(None);
        }
        let participants = scan.splits.len() + 1 + usize::from(scan.leader_end.is_some());
        let bounds = self.resolver()?.integer_partitions(relation.oid(), column.id, participants)?;
        if bounds.len() + 1 != participants { return Ok(None); }
        let mut bounds = bounds.into_iter();
        if scan.leader_end.is_some() { scan.leader_end = bounds.next(); }
        scan.splits = bounds.collect();
        Ok(Some(index.storage))
    }

    fn parallel_scan(&self, table: &BindingId, index: bool, bounded_output: bool, branches: usize)
        -> error::Result<Option<optimizer::physical_planner::ParallelScan>> {
        use variables::{Key, Value};
        let Some((_, settings)) = self.settings else { return Ok(None) };
        let integer = |key| match settings.get(key) {
            Some(Value::Integer(value)) => *value,
            _ => 0,
        };
        let cost = |key| match settings.get(key) {
            Some(Value::Text(value)) => value.parse::<f64>().unwrap_or(f64::INFINITY),
            _ => f64::INFINITY,
        };
        let workers = integer(Key::MaxParallelWorkersPerGather);
        if workers == 0 || table.is_virtual() { return Ok(None); }
        let relation = self.resolve(table)?;
        if relation.is_temporary() || relation.has_row_security() || relation.has_descendants()
            || !relation.codec().compact_primary() || relation.is_partitioned() || relation.codec().has_virtual_columns()
        {
            return Ok(None);
        }
        // Each Gather owns scoped OS threads. Bound the per-statement
        // fanout even if both configuration limits are very large.
        let requested = self.resolver()?.parallel_workers(relation.oid())?;
        let count = requested.unwrap_or(branches.max(2)).min(workers as usize).min(8);
        if count == 0 { return Ok(None); }
        let rows = f64::from(self.resolver()?.estimated_rows(relation.oid())?.unwrap_or(1000.));
        let width = if index { 16 } else { 28 + 4 * relation.codec().layout().len() };
        let pages = (rows * width as f64 / 8192.).ceil();
        let min = if index { Key::MinParallelIndexScanSize } else { Key::MinParallelTableScanSize };
        // An ungrouped partial aggregate or a worker applying LIMIT 1
        // transfers at most one row. Explicit worker counts override the
        // minimum relation size, but not the Gather cost comparison.
        let transfer = if bounded_output { count as f64 } else { rows };
        let overhead = cost(Key::ParallelSetupCost) + transfer * cost(Key::ParallelTupleCost);
        if (requested.is_none() && pages < integer(min) as f64) || overhead >= (pages + 0.01 * rows) / 2. {
            return Ok(None);
        }
        let mut splits = Vec::new();
        let mut leader_end = None;
        if !index && has_heap_locator(&relation) {
            // Divide the estimated locator span, always scanning both
            // unbounded tails even when statistics are stale.
            let leader = settings.boolean(Key::ParallelLeaderParticipation);
            let streams = count + usize::from(leader);
            for i in 1..streams {
                let end = (rows.max(streams as f64) * i as f64 / streams as f64) as i64;
                if end == i64::MAX { break; }
                if i == 1 && leader { leader_end = Some(end); }
                else if splits.last().is_none_or(|&s| end > s) { splits.push(end); }
            }
        } else if !index && count > 1 {
            // An explicit signed primary key has no known density.
            splits.push(-1);
        }
        Ok(Some(optimizer::physical_planner::ParallelScan { splits, leader_end }))
    }

    fn seqscan_enabled(&self) -> bool {
        self.settings.is_none_or(|(_, settings)| settings.boolean(variables::Key::EnableSeqscan))
    }

    fn sort_enabled(&self) -> bool {
        self.settings.is_none_or(|(_, settings)| settings.boolean(variables::Key::EnableSort))
    }

    fn debug_worker(&self, root: &physical_plan::Operator<BindingId, Oid>) -> bool {
        single_copy::enabled(self, root)
    }

    fn work_mem_bytes(&self) -> Option<usize> {
        self.settings.map(|(_, settings)| settings.work_mem_bytes())
    }

    fn memoize_enabled(&self) -> bool {
        self.settings.is_none_or(|(_, settings)| settings.boolean(variables::Key::EnableMemoize))
    }

    fn presorted_aggregate_enabled(&self) -> bool {
        self.settings.is_none_or(|(_, settings)| settings.boolean(variables::Key::EnablePresortedAggregate))
    }

    fn incremental_sort_enabled(&self) -> bool {
        self.settings.is_none_or(|(_, settings)| settings.boolean(variables::Key::EnableIncrementalSort))
    }
    fn eager_aggregate_enabled(&self) -> bool {
        self.settings.is_none_or(|(_, settings)| settings.boolean(variables::Key::EnableEagerAggregate))
    }
    fn hash_aggregation_enabled(&self) -> bool {
        self.settings.is_none_or(|(_, settings)| settings.boolean(variables::Key::EnableHashagg))
    }

    fn tuple_index(
        &mut self, table: &BindingId, filters: &[query::Predicate], order: &[u64], bounded: bool,
    ) -> error::Result<Option<(Oid, physical_plan::TupleSearch)>> {
        tuple::choose(self, table, filters, order, bounded)
    }

    fn catalog_index(&self, table: &BindingId, encoding: row_store::IndexEncoding, slots: &[usize])
        -> error::Result<Option<Oid>>
    {
        if table.is_virtual() || table.version.oid >= Oid::FIRST_USER {return Ok(None);}
        let relation = self.resolve(table)?;
        Ok(relation.catalog_index(encoding, slots))
    }

    fn find_index<V>(
        &mut self,
        table: &BindingId,
        allowed: impl Fn(&[u8]) -> bool,
        mut match_column: impl FnMut(u64, bool) -> Option<V>,
    ) -> error::Result<Option<(Oid, V)>> {
        if table.is_virtual() {
            return Ok(None);
        }
        let relation = self.resolve(table)?;
        if relation.has_descendants() {
            return Ok(None);
        }
        let prefer_index = self.settings.is_some_and(|(_, settings)| {
            matches!(settings.get(variables::Key::EnableSeqscan), Some(variables::Value::Bool(false)))
        });
        for index in relation.logical_indexes().filter(|i| !i.partial && allowed(i.name)) {
            let use_range = if Some(index.oid) == relation.primary_index_oid() {
                prefer_index && relation.codec().compact_primary()
            } else {
                let encoding = relation.index_target(index.oid)?.encoding;
                if encoding.inverted() {
                    continue;
                }
                prefer_index && encoding == row_store::IndexEncoding::Signed
            };
            if let Some(value) = match_column(index.column, use_range) {
                return Ok(Some((index.oid, value)));
            }
        }
        Ok(None)
    }
}

impl crate::Session {
    // A pending tablet can rewind its sequence at a savepoint. Keep
    // identifiers returned by a rolled-back statement out of circulation.
    pub(crate) fn temporary_row_id<'a>(
        &'a self, engine: &'a engine::DatabaseStore, tx: &'a engine::Transaction, table: &Relation,
    ) -> error::Result<Option<impl Fn(u64) -> error::Result<u64> + 'a>> {
        if !table.is_temporary() || !has_heap_locator(table) {
            return Ok(None);
        }
        let tablet = table.leaf()?.base.tablet;
        Ok(Some(move |id: u64| {
            let mut locators = self.temporary_locators.borrow_mut();
            let last = locators.entry(tablet).or_default();
            let first = last.checked_add(1).ok_or_else(sql_error::invalid_row)?;
            *last = if let Some(count) = std::num::NonZeroU64::new(first.saturating_sub(id)) {
                engine.reserve_row_ids(tx, tablet, count, tx.deadline())?.end - 1
            } else {
                id
            };
            Ok(*last)
        }))
    }
}

// Only heap leaves have an independent physical locator. Never expose
// user-supplied clustered keys as tuple identifiers.
pub(crate) fn has_heap_locator(table: &Relation) -> bool {
    !table.is_partitioned() && !table.has_descendants() && table.codec().columns().first().is_some_and(|column| {
        column.id == 1 && column.visibility == catalog_types::ColumnVisibility::Hidden
    })
}

// Generated DML plans need the original i64 key, including for heaps with
// no user-visible unique constraint. SQL identifiers cannot contain NUL.
pub(crate) const HEAP_LOCATOR: &str = "\0heap_locator";

pub(crate) fn heap_locator(table: &Relation) -> Option<catalog_types::Column> {
    // Joined writes on a heap family project tableoid alongside the local ID.
    // A leaf with its own key has no hidden ID to project.
    let family = table.is_partitioned() && table.leaves().iter().all(has_heap_locator);
    if !family && !has_heap_locator(table) && !table.is_system() { return None; }
    if table.codec().primary_slot() != 0 { return None; }
    let mut column = table.codec().columns().first()?.clone();
    if column.visibility != catalog_types::ColumnVisibility::Hidden { return None; }
    column.name = HEAP_LOCATOR.as_bytes().to_vec();
    Some(column)
}

fn partition_choices(filters: &[query::Predicate]) -> Vec<catalog::partition::JoinRestriction<'_>> {
    use catalog::partition::{Datum, JoinRestriction};
    filters.iter().filter_map(|test| match test {
        query::Predicate::NullTest { operand, negated: false, row_width: None } => Some(JoinRestriction::Values(operand, vec![Datum::Null])),
        query::Predicate::Membership { subject, values, operator, negated: false, .. }
            if optimizer::access::key_comparison(*operator) == Some(sql_types::postgres::Comparison::Eq)
                && test.is_immutable() => {
            let ty = subject.sql_type()?;
            let subject = match subject {
                query::Expr::Call { function: query::Function::Cast, operands, .. }
                    if ty.oid() == Oid::TEXT && operands.len() == 1
                        && operands[0].sql_type()?.oid() == Oid::TEXT
                        && operands[0].sql_type()?.text_collation() == ty.text_collation() => &operands[0],
                other => other,
            };
            let values = values.iter().map(|v| {
                let input = v.sql_type()?;
                let text = ty.oid() == Oid::TEXT && matches!(input.oid(), Oid::VARCHAR | Oid::TEXT);
                if v.depends_on_row() || input != ty && !text { return None; }
                Datum::from_value(&crate::select::constant_value(v)?).ok()
            }).collect::<Option<Vec<_>>>()?;
            Some(JoinRestriction::Values(subject, values))
        }
        _ => optimizer::physical_planner::integer_intervals(test).map(|(col,ranges)| JoinRestriction::Intervals(col, ranges)),
    }).collect()
}

fn partition_equalities<'a>(
    filters: &'a [query::Predicate], parameters: &[values::ScalarValue],
) -> Vec<(&'a query::Expr, catalog::partition::Datum)> {
    let mut equal = Vec::new();
    for predicate in filters {
        let query::Predicate::Compare {
            operator, left, right, ..
        } = predicate else { continue; };
        if optimizer::access::key_comparison(*operator) != Some(sql_types::postgres::Comparison::Eq) { continue; }
        let (key, constant) = if left.depends_on_row() { (left, right) } else { (right, left) };
        let text = key.sql_type().is_some_and(|t| t.oid() == Oid::TEXT)
            && constant.sql_type().is_some_and(|t| matches!(t.oid(), Oid::TEXT | Oid::VARCHAR));
        let key = match key {
            query::Expr::Call { function: query::Function::Cast, operands, .. }
                if text && operands.len() == 1 && operands[0].sql_type().is_some_and(|t|
                    t.oid() == Oid::TEXT && Some(t.text_collation()) == key.sql_type().map(|k| k.text_collation())) => &operands[0],
            other => other,
        };
        if !key.depends_on_row() || (!text && key.sql_type() != constant.sql_type()) {
            continue;
        }
        let datum = |value: &values::ScalarValue| catalog::partition::Datum::from_value(value).ok();
        let value = match constant {
            query::Expr::Parameter(query::BoundParameter::Prepare { index, .. }
                | query::BoundParameter::Value { index, .. }) => parameters.get(*index).and_then(datum),
            _ => crate::select::constant_value(constant).as_ref().and_then(datum),
        };
        if let Some(datum) = value {
            equal.push((key, datum));
        }
    }
    equal
}

fn require_populated(relation: &catalog::ResolvedRelation<'_, '_>) -> error::Result<()> {
    if !relation.is_populated() {
        let mut report = sql_error::Diagnostic::error(sql_error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!(r#"materialized view "{}" has not been populated"#, relation.name().table));
        report.hint = Some("Use the REFRESH MATERIALIZED VIEW command.".into());
        return Err(report.into());
    }
    Ok(())
}

fn base_table(relation: catalog::ResolvedRelation<'_, '_>, snapshot: &Snapshot, actor: Oid, via: Option<Oid>) -> error::Result<ReadTable<Source>> {
    require_populated(&relation)?;
    let name = relation.name().table.as_bytes().to_vec();
    let policy = relation.policy_actor(actor, via)?;
    let system_table = relation.is_system();
    let catalog::ScanDefinition {
        mut columns, mut slots, virtuals, primary_key, row_key, mut hidden_columns, has_rowid, source,
    } = relation.scan_definition()?;
    // Keep the original physical column ID and slot. Read access then uses
    // the same primary-key selection as any other signed integer column.
    for column in &mut hidden_columns {
        if has_rowid && column.id == catalog_types::ROWID_COLUMN {
            column.name = catalog::ROWID_NAME.as_bytes().to_vec();
        } else if primary_key == Some(column.id) && slots.first() == Some(&column.id)
            && (column.id == catalog_types::ROWID_COLUMN || system_table)
        {
            column.name = HEAP_LOCATOR.as_bytes().to_vec();
        } else {
            column.name = format!("\0storage_{}", column.id).into_bytes();
        }
    }
    // Explicit names can resolve system attributes. Star expansion and
    // NATURAL joins only use user attributes.
    let mut system = |id, name: &str, ty: sql_types::Oid| -> error::Result<()> {
        columns.columns.push(catalog_types::Column {
            id,
            name: name.as_bytes().to_vec(),
            visibility: catalog_types::ColumnVisibility::Hidden,
            width: catalog_types::ColumnWidth::Default,
            not_null_for_read: true,
            auto_increment: false,
            generated: false,
            column_type: binding::column_type(ty.sql_type(), false)?,
        });
        slots.push(id);
        Ok(())
    };
    system(catalog::TABLE_OID_COLUMN, catalog::TABLE_OID_NAME, sql_types::Oid::OID)?;
    system(catalog::XMIN_COLUMN, catalog::XMIN_NAME, sql_types::Oid::XID)?;
    // The private fields already have storage slots.
    columns.columns.extend(hidden_columns);
    Ok(ReadTable {
        virtuals, name, columns, slots, primary_key, row_key,
        ordinary_columns: true,
        fulltext_columns: false,
        handle: Source::Stored(source, snapshot.clone(), policy),
    })
}

fn common_table(slot: usize, entry: &CommonRows) -> error::Result<ReadTable<Source>> {
    if entry.columns.is_empty() {
        return Err(binding::catalog::missing_cte_returning(&entry.name));
    }
    let columns: Vec<_> = entry.columns.iter().enumerate().map(|(i, output)| catalog_types::Column {
        width: catalog_types::ColumnWidth::Default,
        id: i as u64 + 1,
        name: output.name.clone(),
        visibility: if i < entry.columns.len() - entry.implicit_suffix.unwrap_or(0) {
            catalog_types::ColumnVisibility::Visible
        } else {
            catalog_types::ColumnVisibility::Invisible
        },
        not_null_for_read: !output.descriptor.nullable,
        auto_increment: false,
        generated: false,
        column_type: output.descriptor.clone(),
    }).collect();
    let version = std::num::NonZeroU64::new(slot as u64 + 1).ok_or_else(sql_error::invalid_row)?;
    Ok(ReadTable {
        handle: Source::Common(catalog::RelationVersion { oid: Oid::INVALID, revision: version }, slot),
        name: entry.name.clone(),
        slots: columns.iter().map(|c| c.id).collect(),
        columns: catalog_types::Table {
            schema: Vec::new(), id: Oid::INVALID, version, columns,
        },
        primary_key: None, row_key: Vec::new(), ordinary_columns: true, fulltext_columns: false, virtuals: Default::default(),
    })
}

fn virtual_table(
    relation: &catalog::ResolvedRelation<'_, '_>,
    view: VirtualSource,
) -> error::Result<ReadTable<Source>> {
    let oid = relation.oid();
    let version = relation.revision()?;
    let columns = crate::system_view::columns(view.fields());
    let name = relation.name().table.as_bytes().to_vec();
    Ok(ReadTable {
        handle: Source::Virtual(catalog::RelationVersion { oid, revision: version }, view),
        name,
        slots: columns.iter().map(|c| c.id).collect(),
        columns: catalog_types::Table {
            schema: relation.name().schema.as_bytes().to_vec(),
            id: oid,
            version,
            columns,
        },
        primary_key: None, row_key: Vec::new(),

        ordinary_columns: true,
        fulltext_columns: false,
        virtuals: Default::default(),
    })
}
