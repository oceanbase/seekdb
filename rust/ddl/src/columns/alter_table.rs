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

//! Statement-wide ALTER execution. Only prepared plans enter catalog
//! staging. Row work owns the old and new descriptors, never the edit snapshot.
use super::*;

struct PreparedAlter<'a> {
    mode: AlterMode,
    tree: catalog::LockedTree,
    plans: Vec<Option<Alteration<'a>>>,
    // Each child maps its existing column IDs to their prior NOT NULL state.
    descendants: Vec<(catalog::Oid, std::collections::BTreeMap<u64, bool>)>,
    deletions: Vec<(ObjectAddress, DropBehavior)>,
    partition_keys: Vec<catalog::InlineIndex>,
    rebuilds: Vec<catalog::PartitionKeyRebuild>,
}

struct RequiredValidation {
    id: catalog::Oid,
    set_local: bool,
}

enum ForeignChange {
    Alter { id: catalog::Oid, timing: Option<catalog::ConstraintTiming>, enforced: Option<bool> },
    Validate(catalog::Oid),
}

// Relation-level commands apply only to the named table. They must survive
// a no-op layout plan, including a statement that only adds foreign keys.
#[derive(Default)]
pub(super) struct RelationChanges<'a> {
    pub(super) foreign_parents: BTreeSet<catalog::Oid>,
    foreign_keys: Vec<catalog::ForeignKeySpec<'a>>,
    foreign_changes: Vec<ForeignChange>,
    retained_columns: Vec<Vec<u8>>,
    pub(super) retained_checks: Vec<Vec<u8>>,
    pub(super) retained_requirements: Vec<Vec<u8>>,
    required_validations: Vec<RequiredValidation>,
    options: Vec<catalog::RelationOption<'a>>,
    persistence: Option<(bool, i64)>,
}

impl<'a> Alteration<'a> {
    pub fn add_foreign_key(&mut self, key: catalog::ForeignKeySpec<'a>) {
        self.relation.foreign_keys.push(key);
    }

    pub fn alter_constraint(
        &mut self,
        table: &LockedTable<'_>,
        name: &'a [u8],
        timing: Option<catalog::ConstraintTiming>,
        enforced: Option<bool>,
        only: bool,
    ) -> error::Result<()> {
        use catalog::{Error, ValidationTarget};
        let root = table.target.oid() == table.root.oid();
        let constraint = || String::from_utf8_lossy(name).into_owned();
        let relation = || table.root.name().to_owned();
        // The ADD pass has bound these constraints, but their catalog rows
        // do not exist yet. Publish only the final state of a new object.
        if let Some(key) = self.relation.foreign_keys.iter_mut().find(|k| k.name.map(str::as_bytes) == Some(name)) {
            if let Some(enabled) = enforced {
                key.state = key.state.with_enforcement(enabled);
            }
            if let Some(value) = timing {
                key.timing = value;
            }
            return Ok(());
        }
        use super::super::CheckChange;
        let mut previous = None;
        for change in &mut self.expressions.checks {
            match change {
                CheckChange::Add { name: Some(added), state, .. } if added.as_bytes() == name => {
                    if timing.is_some() {
                        return Err(Error::NotForeignKey(constraint(), relation()).into());
                    }
                    *state = state.with_enforcement(enforced.ok_or(Error::InvalidCatalog)?);
                    return Ok(());
                }
                CheckChange::Enforcement { name: prior, enabled, .. } if *prior == name => previous = Some(*enabled),
                _ => {}
            }
        }
        match table.catalog.validation_target(table.root.oid(), name) {
            Ok(ValidationTarget::ForeignKey { id, parent }) => {
                if root {
                    self.relation.foreign_parents.insert(parent);
                    self.relation.foreign_changes.push(ForeignChange::Alter { id, timing, enforced });
                }
            }
            Ok(ValidationTarget::Check { inherit, enforced: current }) if timing.is_none() => {
                let enabled = enforced.ok_or(Error::InvalidCatalog)?;
                if enabled && previous.unwrap_or(current) {
                    return Ok(());
                }
                if only && inherit && table.has_descendants {
                    return Err(Error::AlterConstraintChildren.into());
                }
                if root || (inherit && table.target.ordinary()) {
                    self.expressions.checks.push(CheckChange::Enforcement {
                        name, enabled, inherited: !root,
                    });
                }
            }
            // An ADD FOREIGN KEY plan is present on the root only.
            Err(Error::ConstraintNotFound) if !root => {}
            Err(Error::ConstraintNotFound) => return Err(Error::MissingConstraint(constraint(), relation()).into()),
            Err(Error::WrongObjectType) | Ok(_) => {
                return Err(if timing.is_some() {
                    Error::NotForeignKey(constraint(), relation())
                } else {
                    Error::CannotChangeEnforcement(constraint(), relation())
                }.into());
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub(super) fn existing_not_null(
        &mut self, table: &LockedTable<'_>, name: &[u8], only: bool,
    ) -> error::Result<bool> {
        if self.column(name).is_some_and(|c| self.dropped_requirements.contains(&c.storage.id)) {
            return Ok(false);
        }
        let Some(id) = table.catalog.existing_not_null(table.root, table.target, name, only)? else {
            return Ok(false);
        };
        if table.root.oid() == table.target.oid() {
            self.relation.required_validations.push(RequiredValidation { id, set_local: true });
        } else if !table.target.ordinary() {
            // A partition with a local constraint still needs to acquire
            // membership when the parent first becomes NOT NULL.
            self.layout_changed = true;
        }
        Ok(true)
    }

    pub fn validate_constraint(&mut self, table: &LockedTable<'_>, name: &'a [u8]) -> error::Result<()> {
        // A preceding ADD in the same command is not yet visible in pg_constraint.
        if let Some(key) = self.relation.foreign_keys.iter_mut().find(|k| k.name.map(str::as_bytes) == Some(name)) {
            if !key.state.enforced() {
                return Err(catalog::Error::CheckNotEnforced.into());
            }
            key.state = catalog::CheckState::Validated;
            return Ok(());
        }
        if self.expressions.checks.iter().any(|c| c.explicit_name().map(str::as_bytes) == Some(name)) {
            self.expressions.checks.push(super::super::CheckChange::Validate(name));
            return Ok(());
        }
        match table.catalog.validation_target(table.root.oid(), name)? {
            catalog::ValidationTarget::NotNull(id) => {
                if table.target.oid() == table.root.oid() {
                    self.relation.required_validations.push(RequiredValidation { id, set_local: false });
                }
            }
            catalog::ValidationTarget::ForeignKey { id, .. } => {
                if table.target.oid() == table.root.oid() {
                    self.relation.foreign_changes.push(ForeignChange::Validate(id));
                }
            }
            catalog::ValidationTarget::Check { inherit, .. } => {
                if table.target.oid() == table.root.oid() || (table.target.ordinary() && inherit) {
                    self.expressions.checks.push(super::super::CheckChange::Validate(name));
                }
            }
        }
        Ok(())
    }

    pub fn retain_child_column(&mut self, name: &[u8]) {
        self.relation.retained_columns.push(name.to_vec());
    }

    pub fn set_persistence(&mut self, table: &LockedTable<'_>, unlogged: bool) -> error::Result<()> {
        if self.relation.persistence.is_some() {
            return Err(catalog::Error::ConflictingPersistence.into());
        }
        if table.target.unlogged() != unlogged {
            self.relation.persistence = Some((unlogged, table.target.attribute_count()));
        }
        Ok(())
    }

    pub fn alter_options(&mut self, changes: &[catalog::RelationOption<'a>]) {
        // Each SET/RESET removes affected entries before appending assignments.
        self.relation
            .options
            .retain(|old| !changes.iter().any(|c| c.name == old.name));
        self.relation.options.extend_from_slice(changes);
    }
}

#[derive(Default)]
pub struct AlterNotices {
    pub merged: Vec<String>,
    pub cascaded: Vec<String>,
}

#[derive(Default)]
struct RowPhase<'a> {
    foreign_keys: Vec<catalog::ForeignKey>,
    rows: Vec<RowWork<'a>>,
    indexes: Vec<catalog::IndexBuild>,
    record_indexes: catalog::RecordIndexes,
    notices: AlterNotices,
}

impl<'bind> PreparedAlter<'bind> {
    fn prepare(
        catalog: &CatalogEdit<'_>,
        tree: catalog::LockedTree,
        mode: AlterMode,
        mut prepare: impl FnMut(&LockedTable<'_>, &mut Alteration<'bind>) -> error::Result<()>,
    ) -> error::Result<Option<Self>> {
        let catalog::LockedTree {
            parents,
            tables,
            owners,
        } = &tree;
        let affected = tables.iter().map(|t| t.table().oid).collect();
        let descendants = if mode == AlterMode::Definition && parents.is_empty() {
            tables
                .iter()
                .skip(1)
                .map(|t| {
                    (
                        t.table().oid,
                        t.table()
                            .schema()
                            .columns
                            .iter()
                            .map(|c| (c.definition.storage.id, !c.definition.nullable))
                            .collect(),
                    )
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let mut deletions = Vec::new();
        let mut plans: Vec<Option<Alteration<'bind>>> =
            Vec::with_capacity(parents.len() + tables.len());
        let mut inherit_checks = false;
        let mut partition_keys = Vec::<catalog::InlineIndex>::new();
        let mut rebuilds = Vec::new();
        let mut required_by_primary: Vec<Vec<u8>> = Vec::new();
        let mut only_primary = false;
        // Parents precede their children. Finish all plans before writing
        // any catalog records, including when a deep key blocks the edit.
        let targets = parents
            .iter()
            .map(|p| p.columns())
            .chain(tables.iter().map(|t| t.columns()));
        let root = targets.clone().next().ok_or(catalog::Error::InvalidCatalog)?;
        for (index, target) in targets.enumerate() {
            let locked = LockedTable {
                has_descendants: parents.len() + tables.len() > 1,
                affected: &affected,
                catalog,
                root,
                target,
            };
            let owner = owners
                .get(&target.oid())
                .and_then(|&i| plans[i].as_ref())
                .map(|p| &p.schema);
            catalog.check_primary_requirements(target, &required_by_primary)?;
            if only_primary {
                for key in &required_by_primary {
                    if target.schema().columns.iter().any(|c| c.lifetime.contains(target.schema().generation)
                        && c.definition.name == *key && c.definition.nullable)
                    {
                        return Err(catalog::Error::PartitionColumnMismatch(format!(
                            r#"column "{}" of table "{}" is not marked NOT NULL"#,
                            String::from_utf8_lossy(key), target.name(),
                        )).into());
                    }
                }
            }
            let mut plan = locked.plan(mode, inherit_checks, owner, &required_by_primary, &mut |locked, plan| {
                prepare(locked, plan)?;
                // The index tree will attach this local primary index after all
                // leaf rewrites are staged. Reuse any existing compatible key.
                if target.has_storage() && target.is_partition() && plan.schema.primary_key().is_none() {
                    if let Some(key) = partition_keys.iter().find(|key| key.primary && !key.only
                        && key.timing == catalog::ConstraintTiming::Immediate)
                    {
                        let mut local = key.clone();
                        local.generated = true;
                        plan.unique.push(local);
                    }
                }
                Ok(())
            })?;
            if let Some(plan) = &mut plan {
                // A new primary key implies NOT NULL throughout the tree.
                // Only declarative partitions also inherit its backing index.
                if index == 0 {
                    if let Some(key) = plan.new_keys().find(|key| key.primary) {
                        only_primary = key.only;
                        required_by_primary.clone_from(&key.columns);
                    } else if root.schema().primary_key().is_none() {
                        required_by_primary.extend(plan.schema.primary_columns().into_iter()
                            .map(|(_, key)| key.definition.name.clone()));
                    }
                    catalog.check_primary_requirements(target, &required_by_primary)?;
                }
                if index == 0 && !parents.is_empty() {
                    partition_keys.append(&mut plan.unique);
                    if plan.rebind.is_some() {
                        for rebuild in catalog.partition_key_rebuilds(root, &plan.schema)? {
                            if !plan.deletions.iter().any(|(object, _)| *object == rebuild.address) {
                                deletions.push((rebuild.address, DropBehavior::Restrict));
                                rebuilds.push(rebuild);
                            }
                        }
                    }
                }
                if index < parents.len()
                    && (!plan.serials.is_empty()
                        || !plan.unique.is_empty()
                        || plan.schema.primary_key().is_some())
                {
                    return Err(catalog::Error::UnsupportedConstraint.into());
                }
                if index == 0 {
                    inherit_checks = !plan.expressions.checks.is_empty();
                }
                deletions.append(&mut plan.deletions);
            } else if index == 0 {
                return Ok(None);
            }
            plans.push(plan);
        }

        Ok(Some(Self {
            mode,
            tree,
            plans,
            descendants,
            deletions,
            partition_keys,
            rebuilds,
        }))
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn alter_inheritance(
        &self,
        child: TableName<'_>,
        expected: RelationVersion,
        parent: TableName<'_>,
        detach: bool,
    ) -> error::Result<()> {
        self.execute(|edit| {
            self.check_inactive(expected.oid, child.table, "ALTER TABLE")?;
            edit.alter_inheritance(child, expected, parent, detach)?;
            Ok(())
        })
    }

    /// Bind against the locked definition and publish a single generation.
    /// A stale name resolution retries the whole statement in the session.
    pub fn alter_table<'bind>(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        mode: AlterMode,
        mut prepare: impl FnMut(&LockedTable<'_>, &mut Alteration<'bind>) -> error::Result<()>,
    ) -> error::Result<AlterNotices> {
        self.alter_table_with(name, expected, mode, &mut prepare)
    }

    fn alter_table_with<'bind>(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        mode: AlterMode,
        prepare: &mut dyn FnMut(&LockedTable<'_>, &mut Alteration<'bind>) -> error::Result<()>,
    ) -> error::Result<AlterNotices> {
        self.execute(|catalog| {
            let tree = catalog.lock_alteration(name, expected, mode.lock())?;
            let mut changes = RelationChanges::default();
            let layout = PreparedAlter::prepare(&catalog, tree, mode, |locked, plan| {
                self.check_relation_use(locked.target.oid(), locked.target.name(), "ALTER TABLE")?;
                prepare(locked, plan)?;
                if locked.target.oid() == expected.oid {
                    changes = std::mem::take(&mut plan.relation);
                } else if !plan.relation.retained_columns.is_empty()
                    || !plan.relation.retained_checks.is_empty()
                    || !plan.relation.retained_requirements.is_empty()
                    || !plan.relation.foreign_parents.is_empty()
                    || !plan.relation.foreign_keys.is_empty()
                    || !plan.relation.foreign_changes.is_empty()
                    || !plan.relation.required_validations.is_empty()
                    || plan.relation.persistence.is_some()
                    || !plan.relation.options.is_empty()
                {
                    return Err(catalog::Error::InvalidCatalog.into());
                }
                Ok(())
            })?;
            // Foreign key changes also affect action triggers on the referenced table.
            for &parent in &changes.foreign_parents {
                let name = catalog.lock_referenced_for_change(parent)?;
                self.check_relation_use(parent, &name, "ALTER TABLE")?;
            }
            let mut work = match layout {
                Some(plan) => self.stage_tables(&catalog, name, plan, &changes.retained_columns)?,
                None => RowPhase::default(),
            };
            if !changes.retained_checks.is_empty() || !changes.retained_requirements.is_empty() {
                self.with_catalog(|edit| Ok(edit.localize_partition_constraints(
                    expected.oid, &changes.retained_checks, &changes.retained_requirements,
                )?))?;
            }
            for key in changes.foreign_keys {
                let fk = self.with_catalog(|edit| Ok(edit.stage_foreign_key(name, &key)?))?;
                if key.state.validated() {
                    work.foreign_keys.push(fk);
                }
            }
            for change in changes.foreign_changes {
                let check = self.with_catalog(|edit| Ok(match change {
                    ForeignChange::Alter { id, timing, enforced } => edit.alter_foreign_key(id, timing, enforced)?,
                    ForeignChange::Validate(id) => edit.stage_foreign_validation(id)?,
                }))?;
                work.foreign_keys.extend(check);
            }
            if !changes.options.is_empty() {
                self.with_catalog(|edit| Ok(edit.alter_options(name, &changes.options)?))?;
            }
            let notices = self.finish_alter(work)?;
            for requirement in changes.required_validations {
                self.validate_required(requirement)?;
            }
            // ADD COLUMN acquires sequence ownership after the persistence
            // change. ADD IDENTITY on an existing column acquires it before.
            if let Some((unlogged, original_columns)) = changes.persistence {
                self.with_catalog(|edit| {
                    self.apply_persistence(edit.stage_persistence(name, unlogged, Some(original_columns))?)
                })?;
            }
            Ok(notices)
        })
    }

    fn validate_required(&self, requirement: RequiredValidation) -> error::Result<()> {
        let scans = self.with_catalog(|edit| Ok(edit.stage_required_validation(requirement.id, requirement.set_local)?))?;
        if scans.is_empty() { return Ok(()); }
        for (table, slot) in scans {
            let source = self.storage.read(table.leaf()?.base.tablet)?;
            let mut rows = row_store::scan(table.codec(), &source, None, None)?;
            while let Some(row) = rows.advance()? {
                if row.values()[slot].is_null() {
                    return Err(table.existing_null(slot).into());
                }
            }
        }
        Ok(())
    }

    fn stage_tables<'a>(
        &self,
        catalog: &CatalogEdit<'_>,
        name: TableName<'_>,
        prepared: PreparedAlter<'a>,
        retained_columns: &[Vec<u8>],
    ) -> error::Result<RowPhase<'a>> {
        let PreparedAlter {
            mode,
            tree,
            mut plans,
            descendants,
            deletions,
            partition_keys,
            rebuilds,
        } = prepared;
        let catalog::LockedTree {
            parents,
            mut tables,
            owners,
        } = tree;
        let mut notices = AlterNotices::default();
        // Stage every target's catalog changes before reading any of
        // their rows. A conflict on a later partition must win over an
        // earlier partition's data error.
        let mut work = Vec::new();
        let recheck: BTreeSet<_> = plans.iter().flatten()
            .flat_map(|plan| plan.dependencies.foreign_keys.iter().copied()).collect();
        catalog.lock_foreign_relations(&recheck)?;
        let refresh = !deletions.is_empty() || !parents.is_empty();
        if !deletions.is_empty() {
            let closure = catalog.plan_deletions(deletions.iter().copied())?;
            if deletions.iter().any(|(_, mode)| *mode == DropBehavior::Cascade) {
                let roots: Vec<_> = deletions.iter().map(|(root, _)| *root).collect();
                notices.cascaded = closure.cascade_notices(&roots, self.path)?;
            }
            for (edit, plan) in tables.iter().zip(&mut plans[parents.len()..]) {
                // A parent constraint drop or DROP COLUMN of an INCLUDE
                // attribute can remove the primary index through dependencies.
                if closure.drops_clustered_primary(edit) {
                    if plan.is_none() {
                        *plan = Some(Alteration::new(edit.columns())?);
                    }
                    let plan = plan.as_mut().ok_or(catalog::Error::InvalidCatalog)?;
                    if plan.schema.primary_key().is_some() && !plan.replacing_primary {
                        if let Some(key) = rebuilds.iter().find(|rebuild| rebuild.key.primary) {
                            plan.primary_include.clone_from(&key.key.include);
                        } else {
                            plan.schema.use_row_id().map_err(|_| catalog::Error::InvalidCatalog)?;
                        }
                        if plan.schema.generation == edit.table().schema().generation {
                            plan.schema.generation = plan.schema.generation.checked_add(1)
                                .ok_or(catalog::Error::IdExhausted)?;
                        }
                    }
                }
                if let Some(plan) = plan {
                    closure.apply_column_drops(edit.table().oid, &mut plan.schema)?;
                }
            }
            self.apply_deletions(catalog, closure, &mut tables)?;
        }
        let mut record_indexes = catalog::RecordIndexes::default();
        let mut requirements: Vec<Option<Vec<NotNullName>>> = Vec::with_capacity(parents.len());
        for (i, parent) in parents.iter().enumerate() {
            let inherited = owners
                .get(&parent.columns().oid())
                .and_then(|&id| requirements[id].as_deref());
            let required = if let Some(plan) = plans[i].take() {
                self.apply_parent(
                    parent,
                    plan,
                    name.schema,
                    mode,
                    &mut plans[i + 1..],
                    inherited,
                    &mut notices.merged,
                    &mut record_indexes,
                )?
            } else {
                Some(catalog.inherited_requirements(parent)?)
            };
            requirements.push(required);
        }
        let mut check_names = Vec::new();
        let mut ordinary_names = Vec::<NotNullName>::new();
        for (edit, plan) in tables
            .into_iter()
            .zip(plans.into_iter().skip(parents.len()))
        {
            let inherited = owners
                .get(&edit.table().oid)
                .and_then(|&id| requirements[id].as_deref());
            let Some(mut plan) = plan else { continue };
            // Ordinary parents and leaves share the same staging loop.
            // Use the actual root name, including any collision suffix.
            let table_id = edit.table().oid;
            let collect_names = !descendants.is_empty() && !edit.columns().inherited()
                && mode == AlterMode::Definition;
            for name in plan.not_null.iter_mut().filter(|n| n.constraint.is_empty()) {
                if let Some(parent) = ordinary_names.iter().find(|n| n.column == name.column && !n.no_inherit) {
                    name.constraint.clone_from(&parent.constraint);
                }
            }
            let serials = std::mem::take(&mut plan.serials);
            let next = if mode != AlterMode::Definition {
                self.stage_validation(edit, plan)?
            } else if !refresh && serials.is_empty() {
                self.stage_alteration(catalog, edit, plan, None, &mut notices.merged, &mut check_names, &mut record_indexes)?
            } else {
                // See our own deletes and prior targets before reconciling
                // constraint and index names.
                self.with_catalog(|catalog| {
                    self.stage_alteration(&catalog, edit, plan, inherited, &mut notices.merged, &mut check_names, &mut record_indexes)
                })?
            };
            if collect_names {
                ordinary_names = self.with_catalog(|edit| Ok(edit.requirement_names(table_id)?))?;
            }
            work.extend(next);
            self.own_sequences(name, &serials)?;
        }
        if mode == AlterMode::Definition {
            for (id, existing) in descendants {
                self.with_catalog(|edit| Ok(edit.reconcile_ordinary(id, &existing, retained_columns, &mut notices.merged)?))?;
            }
            for parent in &parents {
                catalog.project_partition_records(parent)?;
            }
        }

        let mut indexes = self.stage_partition_keys(name, &partition_keys)?;
        for rebuild in rebuilds {
            let builds = self.with_catalog(|edit| Ok(edit.create_key_tree(name, &rebuild.key)?))?;
            indexes.extend(builds);
            let key = std::str::from_utf8(&rebuild.key.name).map_err(|_| catalog::Error::InvalidCatalog)?;
            if let Some(comment) = &rebuild.constraint_comment {
                self.comment(name, catalog::CommentTarget::Constraint(key), Some(comment))?;
            }
            if let Some(comment) = &rebuild.index_comment {
                self.comment(TableName { table: key, ..name }, catalog::CommentTarget::Index, Some(comment))?;
            }
        }
        let foreign_keys = if recheck.is_empty() {
            Vec::new()
        } else {
            self.with_catalog(|edit| Ok(edit.rebind_foreign_keys(&recheck)?))?
        };
        Ok(RowPhase {
            foreign_keys,
            rows: work,
            indexes,
            record_indexes,
            notices,
        })
    }

    fn finish_alter(&self, work: RowPhase<'_>) -> error::Result<AlterNotices> {
        for task in work.rows {
            self.apply_rows(task)?;
        }
        self.populate_indexes(work.indexes)?;
        self.rebuild_record_indexes(work.record_indexes)?;
        for fk in work.foreign_keys {
            self.validate_foreign_key(fk)?;
        }
        Ok(work.notices)
    }
}
