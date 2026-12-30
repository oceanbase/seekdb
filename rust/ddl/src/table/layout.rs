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

mod alter_table;
mod changes;
mod conversion;
pub(crate) use changes::{append_column, retype_column, AttributeChange, ColumnAddition};

use crate::{rewrite::RowWork, Ddl, DropBehavior};
use catalog::{
    CatalogEdit, ConstraintTarget, ObjectAddress, RelationVersion, TableEdit, TableName,
};
use catalog_types::{change::NotNullName, native_table::VersionedColumns};
use std::collections::BTreeSet;

pub(crate) use query::RowExpressionKind as ExpressionUse;

type Rebind<'a> =
    dyn Fn(&catalog::Relation, &str, ExpressionUse) -> error::Result<query::Expr> + 'a;

/// One target layout for the entire statement. Column IDs survive drops,
/// renames and changes to the physical key.
pub(crate) struct Alteration<'a> {
    relation: alter_table::RelationChanges<'a>,
    // Metadata-only changes can preserve the entire column generation.
    layout_changed: bool,
    unique: Vec<catalog::InlineIndex>,
    adopted: Vec<(catalog::Oid, catalog::InlineIndex)>,
    removed: BTreeSet<Vec<u8>>,
    // A later primary key can require the column again in the same ALTER.
    dropped_requirements: BTreeSet<u64>,
    rebind: Option<Box<Rebind<'a>>>,
    type_changes: std::collections::BTreeMap<u64, changes::Conversion>,
    transforms: std::collections::BTreeMap<u64, row_store::RowTransform<'a>>,
    pub(crate) expressions: crate::TableExpressions<'a>,
    regenerated: BTreeSet<u64>,
    pub(super) identity_names: catalog_types::change::IdentityNames,
    identity_changes: std::collections::BTreeMap<catalog::Oid, Vec<catalog_types::column_history::SequenceChanges>>,
    /// Only a column born with IDENTITY assigns values to existing rows.
    identity_backfill: BTreeSet<u64>,
    serials: Vec<(catalog::Oid, i64)>,
    schema: VersionedColumns,
    not_null: Vec<NotNullName>,
    primary_name: Option<String>,
    primary_include: Vec<Vec<u8>>,
    replacing_primary: bool,
    cascade: BTreeSet<u64>,
    dependencies: catalog::RevisionDependencies,
    deletions: Vec<(ObjectAddress, DropBehavior)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageAction {
    Metadata,
    Validate,
    Backfill { first: usize },
    Rewrite,
}

impl<'a> Alteration<'a> {
    /// New expressions bind against the completed layout. Existing catalog
    /// expressions only need rebinding after a type or generation change.
    pub fn bind_expressions(
        &mut self,
        expressions: crate::TableExpressions<'a>,
        bind: impl Fn(&catalog::Relation, &str, ExpressionUse) -> error::Result<query::Expr> + 'a,
    ) {
        self.expressions = expressions;
        if self.needs_rebind() {
            self.rebind = Some(Box::new(bind));
        }
    }

    fn needs_rebind(&self) -> bool {
        !self.type_changes.is_empty() || !self.regenerated.is_empty()
    }

    fn new(edit: catalog::ColumnTarget<'_>) -> error::Result<Self> {
        let mut schema = edit.schema().clone();
        schema.generation = schema
            .generation
            .checked_add(1)
            .ok_or(catalog::Error::IdExhausted)?;
        Ok(Self {
            schema,
            relation: Default::default(),
            layout_changed: false,
            unique: Vec::new(),
            adopted: Vec::new(),
            removed: BTreeSet::new(),
            dropped_requirements: BTreeSet::new(),
            rebind: None,
            type_changes: Default::default(),
            transforms: Default::default(),
            expressions: Default::default(),
            regenerated: BTreeSet::new(),
            identity_names: Default::default(),
            identity_changes: Default::default(),
            identity_backfill: BTreeSet::new(),
            serials: Vec::new(),
            not_null: Vec::new(),
            primary_name: None,
            primary_include: Vec::new(),
            replacing_primary: false,
            cascade: BTreeSet::new(),
            dependencies: Default::default(),
            deletions: Vec::new(),
        })
    }

    /// Both ADD PRIMARY KEY and a key declared on a new column replace
    /// the physical locator. The final key identity determines the rewrite.
    fn replace_row_id(&mut self, name: Option<&str>) -> error::Result<()> {
        if self.schema.primary_key().is_some() {
            return Err(catalog::Error::MultiplePrimaryKeys.into());
        }
        if self
            .schema
            .columns
            .first()
            .is_none_or(|c| c.definition.visible)
        {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        self.schema.columns.remove(0);
        self.replacing_primary = true;
        self.primary_name = name.map(str::to_owned);
        Ok(())
    }

    pub fn set_not_null_inheritance(&mut self, table: &LockedTable<'_>, name: &[u8], local: bool) -> error::Result<()> {
        let spec = table.catalog.not_null_inheritance(table.root, name, local)?;
        if table.target.oid() == table.root.oid() {
            self.not_null.push(spec);
            self.layout_changed = true;
            return Ok(());
        }
        if local { return Ok(()); }
        self.add_not_null(table, spec).map_err(|err| match err.downcast::<catalog::Error>() {
            Ok(catalog::Error::NotNullInheritance(name, table)) =>
                catalog::Error::SetNotNullInheritance(name, table).into(),
            Ok(other) => other.into(),
            Err(err) => err,
        })
    }

    pub fn set_not_null(&mut self, table: &LockedTable<'_>, column: &[u8]) -> error::Result<()> {
        if self.existing_not_null(table, column, false)? {
            return Ok(());
        }
        self.add_not_null(table, NotNullName {
            column: column.to_vec(), constraint: String::new(), validated: true, no_inherit: false,
        })
    }

    pub fn local_not_null(&mut self, table: &LockedTable<'_>, name: &[u8], enabled: bool) -> error::Result<()> {
        if enabled {
            if self.existing_not_null(table, name, true)? {
                return Ok(());
            }
            table.catalog.check_local_requirement(table.target)?;
            return self.add_not_null(table, NotNullName {
                validated: true,
                column: name.to_vec(), constraint: String::new(), no_inherit: table.target.ordinary(),
            });
        }
        let slot = self.schema.columns.iter_mut()
            .find(|c| c.lifetime.contains(self.schema.generation) && c.definition.name == name)
            .ok_or_else(|| catalog::Error::UnknownAttribute(
                String::from_utf8_lossy(name).into_owned(), table.target.name().into(),
            ))?;
        if table.catalog.primary_columns(table.target)?
            .is_some_and(|(_, ids)| ids.contains(&slot.definition.storage.id))
        {
            return Err(catalog::Error::PrimaryColumnRequired(String::from_utf8_lossy(name).into()).into());
        }
        if slot.definition.key_position != 0 || slot.definition.identity.is_some() {
            return Err(catalog::Error::RequiredByPrimaryKey.into());
        }
        if !table.target.ordinary() && table.has_descendants {
            self.relation.retained_requirements.push(name.to_vec());
        }
        self.dropped_requirements.insert(slot.definition.storage.id);
        slot.definition.nullable = true;
        self.layout_changed = true;
        Ok(())
    }

    pub fn add_not_null(&mut self, table: &LockedTable<'_>, spec: NotNullName) -> error::Result<()> {
        let slot = self.schema.columns.iter_mut()
            .find(|c| c.lifetime.contains(self.schema.generation) && c.definition.name == spec.column)
            .ok_or_else(|| catalog::Error::UnknownAttribute(
                String::from_utf8_lossy(&spec.column).into_owned(), table.target.name().into(),
            ))?;
        if !slot.definition.nullable && !self.dropped_requirements.contains(&slot.definition.storage.id) {
            table.catalog.check_not_null_inheritance(table.target, &spec)?;
        } else {
            slot.definition.not_null_enabled = true;
            slot.definition.not_null_validated = spec.validated;
        }
        slot.definition.nullable = false;
        self.not_null.push(spec);
        self.layout_changed = true;
        Ok(())
    }

    /// A missing conditional drop leaves the target definition untouched.
    /// Return whether the constraint existed, so SQL can report IF EXISTS.
    pub fn drop_constraint(
        &mut self,
        table: &LockedTable<'_>,
        name: &[u8],
        mode: DropBehavior,
        if_exists: bool,
        only: bool,
        dropped_checks: &mut BTreeSet<catalog::Oid>,
    ) -> error::Result<bool> {
        let target = if self.removed.contains(name) {
            Err(catalog::Error::ConstraintNotFound)
        } else {
            table.catalog.constraint_target(table.root, name)
        };
        if if_exists && matches!(target, Err(catalog::Error::ConstraintNotFound)) {
            return Ok(false);
        }
        let target = target?;
        if only {
            match target {
                ConstraintTarget::Check(_, inherited) => {
                    if table.root.oid() != table.target.oid() {
                        return Ok(true);
                    }
                    if inherited && !table.root.ordinary() && table.has_descendants {
                        self.relation.retained_checks.push(name.to_vec());
                    }
                }
                ConstraintTarget::NotNull(ref name, true) if table.has_descendants => {
                    if table.root.oid() != table.target.oid() {
                        return Ok(true);
                    }
                    self.local_not_null(table, name, false)?;
                    return Ok(true);
                }
                _ => {}
            }
        }
        // Ordinary inheritance propagates CHECK and NOT NULL constraints.
        // Local keys on a child may even have the same name as the parent's.
        if table.target.ordinary() && table.target.oid() != table.root.oid()
            && !matches!(target, ConstraintTarget::NotNull(_, true) | ConstraintTarget::Check(_, true))
        {
            return Ok(true);
        }
        match target {
            ConstraintTarget::NotNull(column, _) => {
                let slot = self
                    .schema
                    .columns
                    .iter_mut()
                    .find(|c| c.lifetime.dropped.is_none() && c.definition.name == column)
                    .ok_or(catalog::Error::InvalidCatalog)?;
                self.dropped_requirements.insert(slot.definition.storage.id);
                slot.definition.nullable = true;
                self.layout_changed = true;
            }
            ConstraintTarget::Primary(address) => {
                self.schema
                    .use_row_id()
                    .map_err(|_| catalog::Error::InvalidCatalog)?;
                self.deletions.push((address, mode));
                self.layout_changed = true;
            }
            ConstraintTarget::Check(address, _) => {
                let address = if table.root.oid() == table.target.oid() {
                    address
                } else {
                    let ConstraintTarget::Check(child, _) =
                        table.catalog.constraint_target(table.target, name)?
                    else {
                        return Err(catalog::Error::InvalidCatalog.into());
                    };
                    child
                };
                if !table.catalog.check_follows_drop(table.target, address, dropped_checks)? {
                    return Ok(true);
                }
                dropped_checks.insert(table.target.oid());
                self.deletions.push((address, mode));
            }
            ConstraintTarget::ForeignKey(address, parent) => {
                // The root owns the FK and its action triggers. Deletion
                // follows dependencies once, never a child's local name.
                if table.target.oid() != table.root.oid() {
                    return Ok(true);
                }
                if parent != table.root.oid() {
                    self.relation.foreign_parents.insert(parent);
                }
                self.deletions.push((address, mode));
            }
            ConstraintTarget::Metadata(address) => {
                self.deletions.push((address, mode));
            }
        };
        self.removed.insert(name.to_vec());
        Ok(true)
    }

    fn new_keys(&self) -> impl Iterator<Item = &catalog::InlineIndex> {
        self.unique.iter().chain(self.adopted.iter().map(|(_, key)| key))
    }

    fn prepare_primary(&mut self, table: &LockedTable<'_>) -> error::Result<bool> {
        let existing = table.catalog.primary_columns(table.target)?
            .filter(|(name, _)| !self.removed.contains(name));
        let mut has_primary = self.schema.primary_key().is_some();
        if let Some((_, keys)) = existing {
            if has_primary {
                return Err(catalog::Error::MultiplePrimaryKeys.into());
            }
            has_primary = true;
            for column in &self.schema.columns {
                if column.lifetime.contains(self.schema.generation) && column.definition.nullable
                    && keys.contains(&column.definition.storage.id)
                {
                    return Err(catalog::Error::PrimaryColumnRequired(String::from_utf8_lossy(&column.definition.name).into()).into());
                }
            }
        }
        let mut changed = false;
        for index in self.unique.iter().chain(self.adopted.iter().map(|(_, key)| key)).filter(|i| i.primary) {
            if has_primary {
                return Err(catalog::Error::MultiplePrimaryKeys.into());
            }
            if index.nulls_not_distinct {
                return Err(catalog::Error::PrimaryNullsNotDistinct.into());
            }
            has_primary = true;
            for key in &index.columns {
                let column = self.schema.columns.iter_mut().find(|c| c.definition.visible
                    && c.lifetime.contains(self.schema.generation) && c.definition.name == *key)
                    .ok_or(catalog::Error::MissingColumn)?;
                changed |= column.definition.nullable;
                column.definition.nullable = false;
            }
        }
        if table.target.has_storage() {
            if let Some((_, key)) = self.adopted.iter().find(|(_, key)| key.primary) {
                self.unique.push(key.clone());
            }
            if let Some(key) = catalog::take_clustered_primary(&mut self.schema, &mut self.unique)? {
                if !key.generated {
                    self.primary_name = Some(std::str::from_utf8(&key.name)?.into());
                }
                self.primary_include = key.include;
                self.replacing_primary = true;
                changed = true;
            }
        }
        Ok(changed)
    }

    /// Decide once from the final layout. A rewrite also validates every
    /// required column, even if several subcommands request a scan.
    fn storage_action(&self, table: &catalog::Table) -> StorageAction {
        let source = table.schema();
        let key = |schema: &VersionedColumns| schema.primary_columns()
            .into_iter().map(|(_, c)| c.definition.storage.id).collect::<Vec<_>>();
        let mut action = StorageAction::Metadata;
        for generated in &self.expressions.generated {
            let Some(target) = self.schema.columns.iter().find(|c| {
                c.definition.name == generated.name && c.lifetime.contains(self.schema.generation)
            }) else {
                continue;
            };
            if !target.definition.storage.virtual_only || self.dependencies.affects_indexes(table) {
                return StorageAction::Rewrite;
            }
            if !target.definition.nullable {
                action = StorageAction::Validate;
            }
        }
        if !self.transforms.is_empty() || key(source) != key(&self.schema) {
            return StorageAction::Rewrite;
        }
        let mut old = source.columns.iter().filter(|c| c.definition.visible);
        for column in self.schema.columns.iter().filter(|c| c.definition.visible) {
            let prior = old.next();
            if !column.lifetime.contains(self.schema.generation) {
                continue;
            }
            let def = &column.definition;
            if prior.is_none() && def.identity.is_some() && self.identity_backfill.contains(&def.storage.id) {
                return StorageAction::Rewrite;
            }
            if prior.is_some_and(|p| {
                let old = &p.definition;
                !self.preserves_storage(def.storage.id) && (old.data_type != def.data_type || old.sql_type != def.sql_type)
            }) {
                if !def.storage.virtual_only {
                    return StorageAction::Rewrite;
                }
                if !def.nullable {
                    action = StorageAction::Validate;
                }
            }
            if !def.nullable
                && !def.has_unvalidated_not_null()
                && prior.map_or(!def.storage.has_original_default, |p| p.definition.nullable)
            {
                action = StorageAction::Validate;
            }
        }
        if self.unique.is_empty() {
            action
        } else {
            StorageAction::Backfill {
                first: table.indexes.len(),
            }
        }
    }
}

/// Ordered by the set of conflicting lock modes, not by the numeric
/// storage lock codes. A batch takes its strongest mode before binding.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AlterMode {
    /// Existing NOT VALID checks already protect concurrent writers.
    Validate,
    /// A new foreign key must fence writes to both relations, but allows reads.
    ForeignKey,
    Definition,
}

impl AlterMode {
    fn lock(self) -> catalog_storage::ObjectLockMode {
        match self {
            Self::Validate => catalog_storage::ObjectLockMode::ShareUpdateExclusive,
            Self::ForeignKey => catalog_storage::ObjectLockMode::ShareRowExclusive,
            Self::Definition => catalog_storage::ObjectLockMode::AccessExclusive,
        }
    }
}

pub(crate) struct LockedTable<'a> {
    catalog: &'a CatalogEdit<'a>,
    root: catalog::ColumnTarget<'a>,
    pub has_descendants: bool,
    affected: &'a BTreeSet<catalog::Oid>,
    pub target: catalog::ColumnTarget<'a>,
}

impl LockedTable<'_> {
    pub fn use_index(
        &self, plan: &mut Alteration<'_>, index: &str, name: Option<&str>, primary: bool,
    ) -> error::Result<()> {
        let key = self.catalog.lock_constraint_index(self.target, index, name, primary)?;
        plan.adopted.push(key);
        Ok(())
    }

    pub fn check_attribute_type(&self, oid: catalog::Oid) -> error::Result<()> {
        Ok(self.catalog.check_attribute_type(self.target, oid)?)
    }

    pub fn check_identity_requirement(&self, column: &[u8]) -> error::Result<()> {
        self.catalog.check_identity_requirement(self.target, column)?;
        Ok(())
    }

    pub fn inherited_requirement(&self, column: &[u8]) -> error::Result<bool> {
        Ok(self.catalog.inherited_requirement(self.target, column)?)
    }

    pub fn check_drop_requirement(&self, column: &[u8]) -> error::Result<()> {
        Ok(self.catalog.check_drop_requirement(self.target, column)?)
    }

    pub fn drop_inherited_not_null(&self, column: &[u8]) -> error::Result<bool> {
        Ok(self.catalog.local_requirement(self.target, column)? == Some(false))
    }

    pub fn adding_parents(&self, added: &BTreeSet<catalog::Oid>) -> error::Result<usize> {
        Ok(self.catalog.adding_parents(self.target, added)?)
    }

    pub fn follows_drop(&self, name: &[u8], dropped: &BTreeSet<catalog::Oid>) -> error::Result<bool> {
        Ok(self.catalog.column_follows_drop(self.target,name,dropped)?)
    }

    pub fn check_generation_parents(&self, name: &str) -> error::Result<()> {
        Ok(self.catalog.check_column_parents(self.target.oid(), name, self.affected)?)
    }

    pub fn check_type_change(&self, name: &[u8], plan: &Alteration<'_>) -> error::Result<()> {
        self.target.check_partition_key(name, false)?;
        if self.target.ordinary() {
            let column = std::str::from_utf8(name).map_err(|_| catalog::Error::MissingColumn)?;
            self.catalog.check_column_parents(self.target.oid(), column, self.affected)
                .map_err(|e| match e {
                    catalog::Error::InheritedColumn(name) =>
                        catalog::Error::AlterInheritedColumn(name, self.target.name().into()),
                    other => other,
                })?;
        }
        self.catalog
            .check_generation_dependency(self.target, name, &plan.schema)?;
        Ok(())
    }

    fn plan<'bind>(
        &self,
        mode: AlterMode,
        inherit_checks: bool,
        owner: Option<&VersionedColumns>,
        primary: &[Vec<u8>],
        prepare: &mut impl FnMut(&LockedTable<'_>, &mut Alteration<'bind>) -> error::Result<()>,
    ) -> error::Result<Option<Alteration<'bind>>> {
        let mut plan = Alteration::new(self.target)?;
        prepare(self, &mut plan)?;
        let mut columns = plan.layout_changed || !plan.transforms.is_empty();
        if plan.type_changes.values().any(|c| *c == changes::Conversion::Pending)
            || (plan.needs_rebind() && plan.rebind.is_none())
        {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        for key in primary {
            let column = plan.schema.columns.iter_mut().find(|c| c.definition.visible
                && c.lifetime.contains(plan.schema.generation) && c.definition.name == *key)
                .ok_or(catalog::Error::MissingColumn)?;
            if column.definition.nullable {
                plan.not_null.push(NotNullName {
                    column: key.clone(), constraint: String::new(), validated: true, no_inherit: false,
                });
                columns = true;
                column.definition.nullable = false;
            } else if self.target.is_partition() && !self.inherited_requirement(key)? {
                // A local requirement still gains a parent. Publish the
                // column change so the constraint's inheritance count follows.
                columns = true;
            }
        }
        columns |= plan.prepare_primary(self)?;
        if mode != AlterMode::Definition
            && (columns
                || !plan.expressions.generated.is_empty()
                || !plan.deletions.is_empty()
                || !plan.unique.is_empty() || !plan.adopted.is_empty()
                || !plan.expressions
                    .checks
                    .iter()
                    .all(|c| matches!(c, crate::CheckChange::Validate(_))))
        {
            return Err(catalog::Error::InvalidCatalog.into());
        }
        if columns {
            if let Some(owner) = owner {
                self.catalog
                    .retain_local_requirements(self.target, &mut plan.schema, owner)?;
            }
            if plan.schema.primary_columns().iter().any(|(_, key)| key.definition.storage.virtual_only) {
                return Err(catalog::Error::VirtualPrimary.into());
            }
            row_store::RowCodec::validate_columns(&plan.schema)?;
            plan.dependencies = self.catalog.revision_dependencies(
                self.target,
                &plan.schema,
                &plan.cascade,
                &plan.dropped_requirements,
                |id| plan.transforms.contains_key(&id) || plan.regenerated.contains(&id),
            )?;
            plan.deletions.append(&mut plan.dependencies.deletions);
        } else if !inherit_checks
            && plan.expressions.checks.is_empty()
            && plan.unique.is_empty() && plan.adopted.is_empty()
            && plan.deletions.is_empty()
        {
            return Ok(None);
        } else {
            plan.schema.generation = self.target.schema().generation;
        }
        Ok(Some(plan))
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn rename_column(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        from: &str,
        to: &str,
        only: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let mut edits = catalog.lock_attributes(name, expected, from, catalog::AttributeOperation::Rename { only })?;
            // Acquire locks root-first, but check and rename the descendants before the root.
            if edits.len() > 1 { edits.rotate_left(1); }
            for edit in edits {
                catalog.stage_column_rename(&edit, to)?;
                if let Some((tablet, revision)) = catalog.publish_attribute(edit)? {
                    self.storage
                        .stage_revision(tablet, revision)?;
                }
            }
            Ok(())
        })
    }

    pub(crate) fn alter_default(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        column: &str,
        bind: impl Fn(&catalog_types::column_history::ColumnDefinition) -> error::Result<Option<Vec<u8>>>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            for edit in catalog.lock_attributes(name, expected, column, catalog::AttributeOperation::Default)? {
                let mut definition = catalog.default_column(&edit)?;
                let expression = bind(&definition)?;
                definition.storage.replace_default_expression(expression);
                catalog.stage_column_default(&edit, &definition)?;
                if let Some((tablet, revision)) = catalog.publish_attribute(edit)? {
                    self.storage
                        .stage_revision(tablet, revision)?;
                }
            }
            Ok(())
        })
    }

    /// Publish the logical layout before the children translate inherited
    /// expressions. The parent has no data to validate or rewrite.
    fn revise_identities(
        &self, catalog: &CatalogEdit<'_>, target: catalog::ColumnTarget<'_>, plan: &Alteration<'_>,
    ) -> error::Result<()> {
        if target.is_partition() {
            return Ok(());
        }
        let released = catalog.revise_identities(target, &plan.schema, &plan.identity_changes)?;
        if !released.is_empty() {
            self.with_catalog(|catalog| {
                self.delete_objects(&catalog, &released, DropBehavior::Restrict, &mut [])
            })?;
        }
        Ok(())
    }

    fn apply_parent<'bind>(
        &self,
        parent: &catalog::PartitionEdit,
        plan: Alteration<'bind>,
        namespace: &str,
        mode: AlterMode,
        plans: &mut [Option<Alteration<'bind>>],
        inherited: Option<&[NotNullName]>,
        merged: &mut Vec<String>,
        record_indexes: &mut catalog::RecordIndexes,
    ) -> error::Result<Option<Vec<NotNullName>>> {
        let affected = if mode == AlterMode::Definition {
            self.with_catalog(|catalog| {
                self.revise_identities(&catalog, parent.columns(), &plan)?;
                let affected = if plan.rebind.is_some() {
                    catalog
                        .stage_affected_expressions(parent.columns(), &plan.dependencies)?
                } else {
                    catalog::AffectedExpressions::default()
                };
                record_indexes.merge(self.project_records(
                    &catalog,
                    catalog.table_record_change(parent.columns(), &plan.schema, |name| {
                        plan.expressions.generated.iter().any(|g| g.name == name)
                    })?,
                )?);
                catalog.stage_parent_columns(
                    parent,
                    &plan.schema,
                    inherited.unwrap_or(&plan.not_null),
                )?;
                if !parent.columns().is_partition() {
                    let columns = parent.columns();
                    let name = TableName { schema: namespace, table: columns.name() };
                    self.create_identities(name, &plan.schema, &plan.identity_names)?;
                }
                Ok(affected)
            })?
        } else {
            catalog::AffectedExpressions::default()
        };
        if !plan.expressions.generated.is_empty() {
            let target = parent.binding_relation(&plan.schema)?.in_schema(namespace);
            self.stage_generated(&target, plan.expressions.generated)?;
        }
        if !affected.checks.is_empty() || !affected.statistics.is_empty() || !plan.expressions.checks.is_empty() {
            let target = parent.binding_relation(&plan.schema)?.in_schema(namespace);
            self.rebind_statistics(&target, affected.statistics, &plan.rebind)?;
            self.rebind_checks(&target, affected.checks, &plan.rebind)?;
            if parent.columns().inherited() {
                // Root checks have already been queued for every descendant.
                self.stage_checks(&target, plan.expressions.checks, false, &mut Vec::new(), merged)?;
            } else {
                self.stage_parent_checks(&target, plan.expressions.checks, plans)?;
            }
        }
        if mode == AlterMode::Definition {
            Ok(Some(self.with_catalog(|catalog| {
                Ok(catalog.inherited_requirements(parent)?)
            })?))
        } else {
            Ok(None)
        }
    }

    fn rebind_statistics(
        &self,
        target: &catalog::Relation,
        statistics: Vec<catalog::StoredStatistics>,
        rebind: &Option<Box<Rebind<'_>>>,
    ) -> error::Result<()> {
        if statistics.is_empty() { return Ok(()); }
        let bind = rebind.as_ref().ok_or(catalog::Error::UnsupportedConstraint)?;
        self.with_catalog(|catalog| {
            for stored in statistics {
                let values = stored.sql.iter().map(|sql| bind(target, sql, ExpressionUse::Statistics))
                    .collect::<error::Result<Vec<_>>>()?;
                catalog.replace_statistics_expressions(stored, values)?;
            }
            Ok(())
        })
    }

    fn rebind_checks(
        &self,
        target: &catalog::Relation,
        affected: Vec<catalog::StoredCheck>,
        rebind: &Option<Box<Rebind<'_>>>,
    ) -> error::Result<Vec<catalog::Check>> {
        if affected.is_empty() {
            return Ok(Vec::new());
        }
        let bind = rebind
            .as_ref()
            .ok_or(catalog::Error::UnsupportedConstraint)?;
        self.with_catalog(|catalog| {
            let mut checks = Vec::new();
            for stored in affected {
                let value = bind(target, &stored.sql, ExpressionUse::Check)?;
                checks.extend(catalog.replace_check(target, stored, value)?);
            }
            Ok(checks)
        })
    }

    fn stage_validation<'a>(
        &self,
        edit: TableEdit,
        plan: Alteration<'a>,
    ) -> error::Result<Option<RowWork<'a>>> {
        let mut table = edit
            .table()
            .clone()
            .into_descriptor()?
            .in_schema(&edit.namespace);
        let required = self.prepare_virtuals(&mut table)?;
        let checks = self.stage_checks(&table, plan.expressions.checks, false, &mut Vec::new(), &mut Vec::new())?;
        Ok((!checks.is_empty()).then(|| RowWork {
            source: table.clone(),
            target: table,
            schema: plan.schema,
            checks,
            transforms: plan.transforms,
            generated: required,
            identities: Vec::new(),
            action: StorageAction::Validate,
            retired: Vec::new(),
        }))
    }

    fn stage_alteration<'a>(
        &self,
        catalog: &CatalogEdit<'_>,
        mut edit: TableEdit,
        plan: Alteration<'a>,
        inherited: Option<&[NotNullName]>,
        merged: &mut Vec<String>,
        check_names: &mut Vec<String>,
        record_indexes: &mut catalog::RecordIndexes,
    ) -> error::Result<Option<RowWork<'a>>> {
        let layout_changed = plan.schema.generation != edit.table().schema().generation;
        if layout_changed {
            self.revise_identities(catalog, edit.columns(), &plan)?;
            record_indexes.merge(self.project_records(
                catalog,
                catalog.table_record_change(edit.columns(), &plan.schema, |name| {
                        plan.expressions.generated.iter().any(|g| g.name == name)
                    })?,
            )?);
        }
        let action = plan.storage_action(edit.table());
        let mut affected = if action == StorageAction::Rewrite || !plan.regenerated.is_empty()
            || plan.dependencies.has_statistics_changes() {
            catalog.stage_affected_expressions(edit.columns(), &plan.dependencies)?
        } else {
            catalog::AffectedExpressions::default()
        };
        let need_rows = action != StorageAction::Metadata
            || plan.dependencies.has_domain_changes()
            || !affected.checks.is_empty()
            || !plan.expressions.is_empty();
        let source = need_rows
            .then(|| edit.table().clone().into_descriptor())
            .transpose()?;
        let adopted = plan.adopted.iter().find(|(_, key)| key.primary)
            .map(|(oid, _)| edit.cluster_existing_index(*oid)).transpose()?;
        let mut retired = self.stage_altered_layout(catalog, &mut edit, &plan.schema, action)?;
        retired.extend(adopted);
        if !affected.indexes.is_empty() {
            let target = edit.binding_relation()?;
            let bind = plan
                .rebind
                .as_ref()
                .ok_or(catalog::Error::UnsupportedConstraint)?;
            for index in &mut affected.indexes {
                let values = index
                    .sql
                    .iter()
                    .map(|sql| bind(&target, sql, ExpressionUse::Index))
                    .collect::<error::Result<Vec<_>>>()?;
                index.bind(catalog, &mut edit, values)?;
            }
        }
        let adding_indexes = !plan.unique.is_empty();
        if adding_indexes {
            self.add_unique_indexes(catalog, &mut edit, plan.unique)?;
        }
        let target = (need_rows && (layout_changed || adding_indexes))
            .then(|| edit.table().clone());
        let change = if layout_changed {
            catalog::TableChange::Columns {
                primary_name: plan.primary_name.as_deref(),
                primary_include: &plan.primary_include,
                not_null: inherited.unwrap_or(&plan.not_null),
            }
        } else if !adding_indexes {
            catalog::TableChange::Storage
        } else {
            catalog::TableChange::Index { constraint: true }
        };
        let namespace = edit.namespace.clone();
        let identities = if layout_changed {
            let target_columns = edit.columns();
            let name = TableName {
                schema: &edit.namespace,
                table: target_columns.name(),
            };
            if target_columns.is_partition() {
                if plan.identity_backfill.is_empty() {
                    Vec::new()
                } else {
                    catalog.partition_identity_counters(target_columns, &plan.schema, &plan.identity_backfill)?
                }
            } else {
                let mut created = self.create_identities(name, &plan.schema, &plan.identity_names)?;
                created.retain(|(id, _)| plan.identity_backfill.contains(id));
                created
            }
        } else {
            Vec::new()
        };
        let ordinary_child = edit.columns().inherited() && edit.columns().ordinary();
        let table_id = edit.table().oid;
        let statistics_target = (!affected.statistics.is_empty()).then(|| edit.binding_relation()).transpose()?;
        catalog.stage_table(edit, change)?;
        if let Some(target) = statistics_target {
            self.rebind_statistics(&target, affected.statistics, &plan.rebind)?;
        }
        for (oid, key) in plan.adopted {
            self.with_catalog(|catalog| Ok(catalog.adopt_constraint_index(table_id, oid, &key)?))?;
        }
        if let Some(source) = source {
            let mut target = if let Some(mut table) = target {
                if action == StorageAction::Rewrite && plan.schema.primary_key().is_some() {
                    self.with_catalog(|edit| Ok(edit.refresh_primary_name(&mut table)?))?;
                }
                table.into_descriptor()?
            } else {
                source.clone()
            }.in_schema(&namespace);
            if !affected.indexes.is_empty() {
                self.with_catalog(|catalog| {
                    for index in affected.indexes {
                        catalog.replace_index_expressions(index)?;
                    }
                    Ok(())
                })?;
            }
            let mut checks = if plan.dependencies.has_domain_changes() {
                catalog.revised_domain_checks(&target, &plan.dependencies)?
            } else {
                Vec::new()
            };
            let mut generated = self.stage_generated(&target, plan.expressions.generated)?;
            if action != StorageAction::Metadata
                || !checks.is_empty()
                || !plan.expressions.checks.is_empty()
                || !affected.checks.is_empty()
            {
                generated.extend(self.prepare_virtuals(&mut target)?);
            }
            if ordinary_child {
                merged.extend(affected.checks.iter().filter_map(|check| check.merged_name().map(str::to_owned)));
            }
            checks.extend(self.rebind_checks(&target, affected.checks, &plan.rebind)?);
            checks.extend(self.stage_checks(&target, plan.expressions.checks, ordinary_child, check_names, merged)?);
            let action = match action {
                StorageAction::Metadata if !checks.is_empty() => StorageAction::Validate,
                other => other,
            };
            if action == StorageAction::Rewrite && target.codec().has_virtual_columns() && !target.indexes().is_empty() {
                target = self.with_catalog(|catalog| Ok(catalog.rewrite_descriptor(table_id)?))?.in_schema(&namespace);
            }
            if action != StorageAction::Metadata {
                return Ok(Some(RowWork {
                    source,
                    target,
                    schema: plan.schema,
                    checks,
                    transforms: plan.transforms,
                    generated,
                    identities,
                    action,
                    retired,
                }));
            }
        }
        Ok(None)
    }
}
