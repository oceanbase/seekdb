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

//! Column changes address a logical definition. Only storage-bearing
//! targets participate in validation, backfill and rewrite.
use super::*;

#[derive(Clone, Copy)]
pub struct ColumnTarget<'a> {
    pub(super) class: &'a Class,
    pub(super) schema: &'a VersionedColumns,
    keys: &'a [usize],
    pub(super) indexes: &'a [Index],
    pub(super) inherited: bool,
}

impl CatalogEdit<'_> {
    pub fn primary_columns(&self, target: ColumnTarget<'_>) -> Result<Option<(Vec<u8>, Vec<u64>)>, Error> {
        if target.class.relkind == "p" {
            let read = self.writer().read;
            for index in read.children::<IndexEntry>(Oid(2678), target.oid())? {
                if index.indisprimary != 0 {
                    let class = read.require::<Class>(index.indexrelid)?;
                    let parts = read.index_parts(&index)?.parts;
                    return Ok(Some((class.relname.into_bytes(), key_columns(&parts)?)));
                }
            }
        } else if let Some(index) = target.indexes.iter().find(|i| i.primary) {
            let keys = if index.parts.is_empty() { vec![index.column] } else { key_columns(&index.parts)? };
            return Ok(Some((index.name.clone(), keys)));
        }
        Ok(None)
    }
}

fn key_columns(parts: &[crate::IndexPart]) -> Result<Vec<u64>, Error> {
    parts.iter().take_while(|p| !matches!(p, crate::IndexPart::Included(_))).map(|part| match part {
        crate::IndexPart::Column(id, _) => Ok(*id),
        _ => Err(Error::InvalidCatalog),
    }).collect()
}

impl ColumnTarget<'_> {
    pub fn inherited(self) -> bool {
        self.inherited
    }

    pub fn name(&self) -> &str {
        &self.class.relname
    }

    pub fn attribute_count(self) -> i64 {
        self.class.relnatts
    }

    pub fn unlogged(self) -> bool {
        self.class.relpersistence == "u"
    }

    pub fn oid(self) -> Oid {
        self.class.oid
    }

    pub fn version(self) -> Result<RelationVersion, Error> {
        let revision = std::num::NonZeroU64::new(self.class._revision.try_into()?)
            .ok_or(Error::InvalidCatalog)?;
        Ok(RelationVersion { oid: self.oid(), revision })
    }

    pub fn has_storage(self) -> bool {
        self.class.relkind == "r"
    }

    pub fn is_partition(self) -> bool {
        self.class.relispartition != 0
    }

    pub fn schema(&self) -> &VersionedColumns {
        self.schema
    }

    /// USING is resolved against the original locked layout. No relation
    /// lookup or index compilation is needed to describe this row.
    pub fn binding_metadata(self, namespace: &str) -> Result<catalog_types::Table, Error> {
        let codec = row_store::RowCodec::new(
            self.schema.clone(),

        )
        .map_err(|_| Error::InvalidCatalog)?;
        Ok(crate::relation::binding_metadata(
            namespace,
            self.version()?,
            &codec,
        ))
    }

    /// A USING expression sees virtual values from the original row, even
    /// if another subcommand replaces the generation expression.
    pub fn virtual_columns(
        self,
        resolver: crate::Resolver<'_, '_>,
    ) -> Result<query::VirtualColumns, Error> {
        let mut expressions = std::collections::BTreeMap::new();
        for column in &self.schema.columns {
            let storage = &column.definition.storage;
            if storage.virtual_only && column.lifetime.contains(self.schema.generation) {
                expressions.insert(
                    storage.id,
                    resolver.generation_expression(self.oid(), &storage.current_default)?,
                );
            }
        }
        Ok(query::VirtualColumns::new(expressions))
    }

    pub fn check_partition_key(self, name: &[u8], drop: bool) -> Result<(), Error> {
        for &slot in self.keys {
            let key = self
                .schema
                .columns
                .iter()
                .filter(|c| c.lifetime.contains(self.schema.generation))
                .nth(slot)
                .ok_or(Error::InvalidCatalog)?;
            if key.definition.name == name {
                return Err(Error::PartitionKeyChange {
                    action: if drop { "drop" } else { "alter" },
                    column: String::from_utf8_lossy(name).into_owned(),
                    relation: self.class.relname.clone(),
                });
            }
        }
        Ok(())
    }
}

impl TableEdit {
    pub fn columns(&self) -> ColumnTarget<'_> {
        ColumnTarget {
            class: &self.before,
            schema: &self.table.schema,
            keys: &[],
            indexes: &self.table.indexes,
            inherited: self.inherited,
        }
    }
}

impl PartitionEdit {
    /// Bind and type-check expressions on the parent's logical row layout.
    pub fn binding_relation(&self, schema: &VersionedColumns) -> Result<crate::Relation, Error> {
        let codec =
            row_store::RowCodec::new(schema.clone())
                .map_err(|_| Error::InvalidCatalog)?;
        crate::Relation::parent(
            &self.parent,
            codec,
            None,
            Vec::new(),
            Default::default(),
        )
    }

    pub fn columns(&self) -> ColumnTarget<'_> {
        ColumnTarget {
            class: &self.parent,
            schema: &self.schema,
            keys: &self.map.slots,
            indexes: &[],
            inherited: self.inherited,
        }
    }
}

/// Partitioned relations appear before their descendants. Each target
/// remembers its immediate parent, for propagating column requirements.
#[derive(Default)]
pub struct LockedTree {
    pub(super) parents: Vec<PartitionEdit>,
    pub(super) tables: Vec<TableEdit>,
    pub(super) owners: std::collections::BTreeMap<Oid, usize>,
}

impl CatalogEdit<'_> {
    pub fn lock_alteration(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        mode: catalog_storage::ObjectLockMode,
    ) -> Result<LockedTree, Error> {
        let class = self.lock_alteration_root(name, expected, mode)?;
        self.lock_descendants(class, mode)
    }

    pub(super) fn lock_alteration_root(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        mode: catalog_storage::ObjectLockMode,
    ) -> Result<Class, Error> {
        self.lock_expected_relation(name, expected, mode, &["r", "p"])
    }

    pub(super) fn lock_expected_relation(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        mode: catalog_storage::ObjectLockMode,
        kinds: &[&str],
    ) -> Result<Class, Error> {
        let class = self.lock_definition(name, kinds, mode)?;
        if class.oid != expected.oid || class._revision != i64::try_from(expected.revision.get())? {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        Ok(class)
    }

    pub fn lock_membership_target(&self, name: TableName<'_>) -> Result<LockedTree, Error> {
        let mode = catalog_storage::ObjectLockMode::AccessExclusive;
        let class = self.lock_definition(name, &["r", "p"], mode)?;
        self.lock_descendants(class, mode)
    }

    pub(super) fn lock_descendants(
        &self,
        class: Class,
        mode: catalog_storage::ObjectLockMode,
    ) -> Result<LockedTree, Error> {
        let root = class.oid;
        let mut tree = LockedTree::default();
        for class in self.lock_hierarchy(class, mode)? {
            let inherited = class.oid != root;
            if class.relkind == "r" {
                let ns = self
                    .writer()
                    .read
                    .require::<Namespace>(class.relnamespace)?;
                let mut edit = self.open_locked(class, &ns.nspname)?;
                edit.inherited = inherited;
                tree.tables.push(edit);
            } else {
                let mut parent = self.open_parent(class)?;
                parent.inherited = inherited;
                for &(id, _) in &parent.map.items {
                    if tree.owners.insert(id, tree.parents.len()).is_some() {
                        return Err(Error::InvalidCatalog);
                    }
                }
                tree.parents.push(parent);
            }
        }
        Ok(tree)
    }

    /// Lock parents before children, in OID order within each family.
    /// Reading links requires neither a row codec nor a partition map.
    pub(super) fn lock_hierarchy(
        &self,
        root: Class,
        mode: catalog_storage::ObjectLockMode,
    ) -> Result<Vec<Class>, Error> {
        self.lock_hierarchy_with(root, mode, |child| self.require_owner(child))
    }

    pub(super) fn lock_hierarchy_with(
        &self,
        root: Class,
        mode: catalog_storage::ObjectLockMode,
        check_inheritor: impl Fn(&Class) -> Result<(), Error>,
    ) -> Result<Vec<Class>, Error> {
        let mut seen = std::collections::BTreeSet::from([root.oid]);
        let mut edges = std::collections::BTreeMap::<Oid, Vec<Oid>>::new();
        let mut queue = vec![root];
        let mut cursor = 0;
        while cursor < queue.len() {
            let class = &queue[cursor];
            cursor += 1;
            if class.relkind != "p" && class.relhassubclass == 0 {
                continue;
            }
            let ordinary = class.relkind == "r";
            let children = self.writer().read.children_in_lock_order(class.oid)?;
            if children.iter().any(|edge| edge.inhdetachpending != 0) {
                self.check_no_detach(class)?;
            }
            for link in children {
                if ordinary {
                    edges.entry(link.inhparent).or_default().push(link.inhrelid);
                    if seen.insert(link.inhrelid) {
                        let r = self.writer().read;
                        let child = r.require::<Class>(link.inhrelid)?;
                        let ns = r.require::<Namespace>(child.relnamespace)?;
                        let name = TableName { schema: &ns.nspname, table: &child.relname };
                        let locked = self.lock_checked(name, &["r"], mode, &check_inheritor)?;
                        if locked.oid != child.oid {
                            return Err(Error::InvalidCatalog);
                        }
                        queue.push(locked);
                    }
                    continue;
                }
                if link.inhseqno != 1 || !seen.insert(link.inhrelid) {
                    return Err(Error::InvalidCatalog);
                }
                queue.push(self.lock_child(link.inhrelid, mode)?);
            }
        }
        // Preserve breadth-first lock acquisition. A child may also be a
        // direct child of its grandparent, so stage edits in dependency order.
        if edges.values().map(Vec::len).sum::<usize>() >= queue.len() {
            let mut pending = std::collections::BTreeMap::<Oid, usize>::new();
            for child in edges.values().flatten() {
                *pending.entry(*child).or_default() += 1;
            }
            let mut order = std::collections::BTreeMap::new();
            let mut ready = std::collections::VecDeque::from([queue[0].oid]);
            while let Some(parent) = ready.pop_front() {
                order.insert(parent, order.len());
                for child in edges.get(&parent).into_iter().flatten() {
                    let count = pending.get_mut(child).ok_or(Error::InvalidCatalog)?;
                    *count -= 1;
                    if *count == 0 { ready.push_back(*child); }
                }
            }
            if order.len() != queue.len() { return Err(Error::InvalidCatalog); }
            queue.sort_by_key(|class| order[&class.oid]);
        }
        Ok(queue)
    }

    pub fn stage_parent_columns(
        &self,
        parent: &PartitionEdit,
        schema: &VersionedColumns,
        names: &[NotNullName],
    ) -> Result<(), Error> {
        let w = self.writer();
        let before = w.layout_base(&parent.parent)?;
        let mut class = before.clone();
        self.validate_and_lock_columns(Some(&class), schema)?;
        class._revision = class._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        class._generation = schema.generation.into();
        class.relnatts = schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .count()
            .try_into()?;
        if parent.inherited {
            w.reconcile_requirements(class.oid, schema, names, inheritance::Membership::Alter)?;
        }
        // A partitioned index has no physical root. Its own pg_attribute
        // rows must follow the parent layout independently of every leaf.
        for entry in w.read.children::<IndexEntry>(Oid(2678), class.oid)? {
            let keys = w.read.index_parts(&entry)?;
            w.refresh_index_attributes(&entry, &keys.parts, schema)?;
        }
        self.alter_attributes(&class, schema, names, parent.inherited)?;
        w.change(Some(&before), Some(&class))
    }
}

impl LockedTree {
    pub fn parents(&self) -> &[PartitionEdit] {
        &self.parents
    }

    pub fn tables(&self) -> &[TableEdit] {
        &self.tables
    }

    pub fn tables_mut(&mut self) -> &mut [TableEdit] {
        &mut self.tables
    }

    /// Plans follow this order. A partition's immediate parent has already been visited.
    pub fn targets(&self) -> impl Iterator<Item = ColumnTarget<'_>> + Clone {
        self.parents.iter().map(PartitionEdit::columns)
            .chain(self.tables.iter().map(TableEdit::columns))
    }

    pub fn parent_slot(&self, oid: Oid) -> Option<usize> {
        self.owners.get(&oid).copied()
    }

    /// Keep the parent edits available for final publication after leaf staging.
    pub fn drain_tables(&mut self) -> impl Iterator<Item = (TableEdit, Option<usize>)> + '_ {
        let owners = &self.owners;
        self.tables.drain(..).map(|edit| {
            let slot = owners.get(&edit.table().oid).copied();
            (edit, slot)
        })
    }

    pub fn into_tables(self) -> Vec<TableEdit> {
        self.tables
    }
}
