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

use super::*;
use crate::{DependencyKind, ObjectAddress};
use catalog_storage::SequenceKey;
use catalog_types::column_history::{ColumnKind, SequenceChanges, SequenceOptions};

impl CatalogEdit<'_> {
    fn lock_counter_relation(&self, relation: &Class) -> Result<(), Error> {
        let namespace = self
            .writer()
            .read
            .require::<Namespace>(relation.relnamespace)?;
        let locked = self.lock_class(
            TableName {
                schema: &namespace.nspname,
                table: &relation.relname,
            },
            &relation.relkind,
            catalog_storage::ObjectLockMode::AccessExclusive,
        )?;
        if locked.oid != relation.oid {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }

    pub(super) fn change_owned_persistence(
        &self,
        owner: Oid,
        persistence: &str,
        original_columns: i64,
    ) -> Result<(), Error> {
        let w = self.writer();
        let mut sequences = w.read.owned_sequences_through(
            ObjectAddress::relation(owner), original_columns,
        )?;
        sequences.sort_unstable_by_key(|seq| seq.oid);
        for class in sequences {
            if class.relpersistence == persistence {
                continue;
            }
            self.lock_counter_relation(&class)?;
            self.copy_counter(class, persistence)?;
        }
        Ok(())
    }

    pub fn stage_sequence_persistence(
        &self,
        name: TableName<'_>,
        unlogged: bool,
    ) -> Result<PersistenceChange, Error> {
        let class = self.persistence_target(name)?;
        if class.relkind != "S" {
            return Err(Error::NotSequence(class.relname));
        }
        self.sequence_persistence(class, unlogged)
    }

    pub fn alter_sequence(
        &self,
        name: TableName<'_>,
        changes: &catalog_types::column_history::SequenceChanges,
    ) -> Result<PersistenceChange, Error> {
        let w = self.writer();
        let class = self.relation_target(w.read, name)?.ok_or(Error::TableNotFound)?;
        if class.relkind != "S" {
            return Err(Error::NotSequence(class.relname));
        }
        let owner = self.lock_sequence_owner(&class)?;
        self.lock_counter_relation(&class)?;
        let before = w.read.require::<Sequence>(class.oid)?;
        let old_width = Oid::as_builtin(before.seqtypid)
            .and_then(|t| t.sql_type().integer_width()).ok_or(Error::InvalidCatalog)?;
        let width = changes.width.unwrap_or(old_width);
        if owner.is_some() && width != old_width {
            return Err(Error::UnsupportedConstraint);
        }
        self.revise_counter(class, before, width, std::slice::from_ref(changes))?;
        let table = owner.map(|owner| self.publish_column_revision(owner)).transpose()?.flatten();
        Ok(PersistenceChange { table })
    }

    /// Both ALTER SEQUENCE and ALTER COLUMN ... SET operate on the last
    /// reservation under the counter lock. START alone must not rewind it.
    fn revise_counter(
        &self,
        class: Class,
        before: Sequence,
        width: sql_types::IntegerWidth,
        changes: &[SequenceChanges],
    ) -> Result<(), Error> {
        let w = self.writer();
        let mut options = before.specification();
        let position = self.tx.allocation_position(class.sequence_key(w.read.db)?)?
            .ok_or(Error::InvalidCatalog)?;
        options.first = position.value;
        let mut called = position.called;
        let mut old = ColumnKind::Signed(before.seqtypid.sql_type().integer_width().ok_or(Error::InvalidCatalog)?);
        let target = ColumnKind::Signed(width);
        let convert = SequenceChanges::default();
        let changes = if changes.is_empty() { std::slice::from_ref(&convert) } else { changes };
        for change in changes {
            options = change.apply(target, Some((old, options))).map_err(Error::SequenceBounds)?;
            called &= change.restart.is_none();
            old = target;
        }
        let after = Sequence {
            seqtypid: sql_types::SqlType::integer(width).ok_or(Error::InvalidCatalog)?.oid(),
            seqstart: options.start,
            seqincrement: options.increment,
            seqmin: options.min,
            seqmax: options.max,
            seqcycle: options.cycle.into(),
            seqcache: options.cache,
            _first: options.first,
            _reset_called: i64::from(called && class.relpersistence == "u"),
            ..before.clone()
        };
        if after != before {
            w.change(Some(&before), Some(&after))?;
        }
        let persistence = class.relpersistence.clone();
        self.replace_counter(class, &persistence, options.first, called)
    }

    fn lock_sequence_owner(&self, class: &Class) -> Result<Option<Class>, Error> {
        let read = self.writer().read;
        // Identity writers use a counter cached in the table descriptor.
        // Lock that table first, matching ALTER TABLE's lock order. Serial
        // defaults instead resolve the sequence OID at statement execution.
        let identity = read
            .outgoing(ObjectAddress::relation(class.oid))?
            .into_iter()
            .find(|d| d.refclassid == Class::DEF.oid && d.refobjsubid > 0 && d.deptype == "i");
        Ok(if let Some(edge) = identity {
            let owner = read.require::<Class>(edge.refobjid)?;
            self.lock_counter_relation(&owner)?;
            if owner.relkind == "p" {
                // Direct inserts use the leaf descriptor, which embeds the
                // parent's identity counter. Fence and invalidate it too.
                let family = self.lock_hierarchy(
                    owner.clone(), catalog_storage::ObjectLockMode::AccessExclusive,
                )?;
                for child in family.iter().skip(1) {
                    self.writer().invalidate_relation(child.oid)?;
                }
            }
            Some(owner)
        } else {
            None
        })
    }

    pub(super) fn sequence_persistence(
        &self,
        class: Class,
        unlogged: bool,
    ) -> Result<PersistenceChange, Error> {
        let owner = self.lock_sequence_owner(&class)?;
        self.lock_counter_relation(&class)?;
        let persistence = if unlogged { "u" } else { "p" };
        if class.relpersistence == persistence {
            return Ok(PersistenceChange::default());
        }
        let table = owner.map(|owner| self.publish_column_revision(owner)).transpose()?.flatten();
        self.copy_counter(class, persistence)?;
        Ok(PersistenceChange { table })
    }

    fn copy_counter(&self, class: Class, persistence: &str) -> Result<(), Error> {
        let w = self.writer();
        let position = self.tx.allocation_position(class.sequence_key(w.read.db)?)?
            .ok_or(Error::InvalidCatalog)?;
        let before = w.read.require::<Sequence>(class.oid)?;
        let after = Sequence {
            _first: position.value,
            _reset_called: i64::from(persistence == "u" && position.called),
            ..before.clone()
        };
        if before != after {
            w.change(Some(&before), Some(&after))?;
        }
        self.replace_counter(class, persistence, after._first, position.called)
    }

    pub(super) fn lock_owned_sequences(
        &self,
        owners: impl Iterator<Item = Oid>,
    ) -> Result<Vec<Class>, Error> {
        let w = self.writer();
        let mut sequences = std::collections::BTreeMap::new();
        for owner in owners {
            for class in w.read.owned_sequences(ObjectAddress::relation(owner))? {
                sequences.insert(class.oid, class);
            }
        }
        for class in sequences.values() {
            self.lock_counter_relation(class)?;
        }
        Ok(sequences.into_values().collect())
    }

    pub fn restart_truncated_sequences(
        &self, targets: &mut TruncateTargets,
    ) -> Result<(), Error> {
        let w = self.writer();
        targets.sequences.drain(..).try_for_each(|class| {
            let before = w.read.require::<Sequence>(class.oid)?;
            if before._first != before.seqstart || before._reset_called != 0 {
                let after = Sequence {
                    _first: before.seqstart,
                    _reset_called: 0,
                    ..before.clone()
                };
                w.change(Some(&before), Some(&after))?;
            }
            let persistence = class.relpersistence.clone();
            self.replace_counter(class, &persistence, before.seqstart, false)
        })
    }

    pub fn reset_unlogged_sequence(
        &self,
        name: TableName<'_>,
    ) -> Result<(), Error> {
        let class = self.lock_class(name, "S", catalog_storage::ObjectLockMode::AccessExclusive)?;
        if class.relpersistence != "u" {
            return Err(Error::InvalidCatalog);
        }
        let seq = self.writer().read.require::<Sequence>(class.oid)?;
        self.replace_counter(class, "u", seq._first, seq._reset_called != 0)
    }

    fn replace_counter(
        &self,
        class: Class,
        persistence: &str,
        value: i64,
        called: bool,
    ) -> Result<(), Error> {
        let w = self.writer();
        let previous = class.sequence_key(w.read.db)?;
        let mut after = class.clone();
        after.relpersistence = persistence.into();
        // A transactional revision can repeat after a savepoint rollback.
        // Session reservations survive rollback, so use a durable, never
        // reused allocation even for two successive RESTARTs in one tx.
        after._generation = i64::from(w.oid()?);
        after._revision = class._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        w.change(Some(&class), Some(&after))?;
        // Generations replace the same metadata row. Retire the previous
        // cache entry before installing its successor, never afterwards.
        self.tx.remove_sequence(previous)?;
        if !self.tx.initialize_sequence(after.sequence_key(w.read.db)?, value, called)? {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }

    /// Preserve sequence identity across type changes. RESTART atomically
    /// swaps the counter generation, so a rollback restores the previous position.
    pub fn revise_identities(
        &self,
        target: ColumnTarget<'_>,
        schema: &VersionedColumns,
        changes: &std::collections::BTreeMap<Oid, Vec<SequenceChanges>>,
    ) -> Result<Vec<ObjectAddress>, Error> {
        let mut released = Vec::new();
        let w = self.writer();
        let before = target
            .schema()
            .columns
            .iter()
            .filter(|c| c.definition.visible);
        let after = schema.columns.iter().filter(|c| c.definition.visible);
        for (index, (old, new)) in before.zip(after).enumerate() {
            let Some(identity) = &old.definition.identity else {
                continue;
            };
            if !new.lifetime.contains(schema.generation) {
                continue;
            }
            let id = identity.sequence;
            let retained = new
                .definition
                .identity
                .as_ref()
                .filter(|next| next.sequence == id);
            let settings = changes.get(&id);
            if retained.is_some()
                && settings.is_none()
                && old.definition.sql_type == new.definition.sql_type
            {
                continue;
            }
            let seq = w.read.require::<Class>(id)?;
            self.lock_counter_relation(&seq)?;
            if retained.is_some() {
                let before = w.read.require::<Sequence>(id)?;
                let width = new.definition.sql_type.as_ref()
                    .and_then(|ty| ty.integer_width()).ok_or(Error::InvalidCatalog)?;
                self.revise_counter(
                    seq, before, width, settings.map_or(&[], Vec::as_slice),
                )?;
                continue;
            }
            // Release the internal edge before asking the dependency planner
            // to check any remaining users of the sequence.
            let column = ObjectAddress::column(target.oid(), (index + 1).try_into()?)?;
            let dep = w
                .read
                .incoming(column)?
                .into_iter()
                .find(|d| d.classid == Class::DEF.oid && d.objid == id && d.deptype == "i")
                .ok_or(Error::InvalidCatalog)?;
            w.remove(&dep)?;
            released.push(ObjectAddress::relation(id));
        }
        Ok(released)
    }

    /// The parent catalog records have been staged before the leaf rewrite.
    /// Match by name because attached partitions can have a different order.
    pub fn partition_identity_counters(
        &self, target: ColumnTarget<'_>, schema: &VersionedColumns, backfill: &std::collections::BTreeSet<u64>,
    ) -> Result<Vec<(u64, crate::SequenceCounter)>, Error> {
        let read = self.writer().read;
        let parents = read.partition_parents(target.class)?;
        let root = parents.last().ok_or(Error::InvalidCatalog)?;
        let attrs = read.attributes(root.oid)?;
        let mut counters = Vec::new();
        for column in &schema.columns {
            let def = &column.definition;
            if def.identity.is_none() || !backfill.contains(&def.storage.id)
                || !column.lifetime.contains(schema.generation) {
                continue;
            }
            let attr = attrs.iter().find(|a| a.attisdropped == 0 && a.attname.as_bytes() == def.name)
                .ok_or(Error::InvalidCatalog)?;
            let identity = read.identity(attr, def.data_type)?;
            counters.push((def.storage.id, read.identity_sequence(&identity)?));
        }
        Ok(counters)
    }

    pub fn stage_identity_sequences(
        &self,
        name: TableName<'_>,
        schema: &VersionedColumns,
        names: &catalog_types::change::IdentityNames,
    ) -> Result<Vec<(u64, crate::SequenceCounter)>, Error> {
        let mut created = Vec::new();
        let w = self.writer();
        let namespace = w
            .read
            .namespace(name.schema)?
            .ok_or(Error::SchemaNotFound)?;
        let table = w
            .read
            .class(name.table, namespace)?
            .ok_or(Error::TableNotFound)?;
        for (index, column) in schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .enumerate()
        {
            let def = &column.definition;
            let Some(identity) = def.identity.as_ref() else {
                continue;
            };
            if identity.sequence != Oid::INVALID || !column.lifetime.contains(schema.generation) {
                continue;
            }
            let column_name = std::str::from_utf8(&def.name).map_err(|_| Error::InvalidCatalog)?;
            let name = if let Some(requested) = names.get(&def.name) {
                if requested.schema.as_deref().is_some_and(|s| s != name.schema) {
                    return Err(Error::SequenceNamespace);
                }
                if w.read.class(&requested.name, namespace)?.is_some() {
                    return Err(Error::TableExists);
                }
                requested.name.clone()
            } else {
                let base = format!("{}_{}_seq", table.relname, column_name);
                w.object_name(&table, &base, true, NameScope::Relation)?
            };
            let key = w.insert_sequence(
                table.relowner,
                namespace,
                &name,
                &table.relpersistence,
                def.sql_type.clone().ok_or(Error::InvalidCatalog)?.oid(),
                identity.options,
            )?;
            created.push((
                def.storage.id,
                crate::SequenceCounter::new(key, name, identity.options, table.relpersistence == "t"),
            ));
            w.record_dependency(
                ObjectAddress::relation(Oid(key.oid)),
                ObjectAddress::column(table.oid, (index + 1).try_into()?)?,
                DependencyKind::Internal,
            )?;
        }
        Ok(created)
    }
}

impl CatalogEdit<'_> {
    pub fn sequence_name(&self, table: TableName<'_>, column: &str) -> Result<String, Error> {
        let w = self.writer();
        let namespace = self.lock_namespace(w.read, table.schema, false)?;
        let base = format!("{}_{}_seq", table.table, column);
        w.available_name(
            namespace.oid,
            Oid::INVALID,
            &base,
            true,
            NameScope::Relation,
            None,
        )
    }

    /// OWNER TO transfers the object. OWNED BY controls its column dependency.
    pub fn change_sequence_owner(&self, name: TableName<'_>, to: &str) -> Result<(), Error> {
        let seq = self.lock_class(name, "S", catalog_storage::ObjectLockMode::AccessExclusive)?;
        let read = self.writer().read;
        let owner = read.role_id(to)?;
        if owner == seq.relowner { return Ok(()); }
        if !read.role_privilege(self.actor, owner, "SET")? {
            return Err(Error::CannotSetRole(to.into()));
        }
        if !read.schema_access(owner, seq.relnamespace, sql_types::postgres::acl::Privileges::CREATE)? {
            return Err(Error::RelationPermission("schema", name.schema.into()));
        }
        if read.outgoing(ObjectAddress::relation(seq.oid))?.iter().any(|d|
            d.refclassid == Class::DEF.oid && d.refobjsubid > 0 && matches!(d.deptype.as_str(), "a" | "i"))
        {
            return Err(Error::SequenceOwnership);
        }
        self.reassign_relation(&seq, owner)
    }

    pub fn alter_sequence_owner(
        &self,
        name: TableName<'_>,
        owner: Option<(TableName<'_>, &str)>,
    ) -> Result<(), Error> {
        use catalog_storage::ObjectLockMode::AccessExclusive;
        let w = self.writer();
        // Classify the referenced object before acquiring mutation locks.
        // A reference to a catalog object must not request schema creation rights.
        let target = if let Some((table, column)) = owner {
            let ns = w.read.namespace(table.schema)?.ok_or(Error::SchemaNotFound)?;
            let class = w.read.class(table.table, ns)?.ok_or(Error::TableNotFound)?;
            let kind = match class.relkind.as_str() {
                "r" | "p" | "v" => None,
                "i" | "I" => Some("indexes"),
                "S" => Some("sequences"),
                "c" => Some("composite types"),
                _ => return Err(Error::WrongObjectType),
            };
            if let Some(kind) = kind {
                return Err(Error::InvalidSequenceOwner { name: class.relname, kind });
            }
            let class = if class.oid < Oid(FIRST) {
                class
            } else {
                self.lock_definition(table, &["r", "p", "v"], AccessExclusive)?
            };
            Some((class, column))
        } else {
            None
        };
        let seq = self.lock_class(name, "S", AccessExclusive)?;
        let source = ObjectAddress::relation(seq.oid);
        let old = w.read.outgoing(source)?.into_iter()
            .find(|d| d.refclassid == Class::DEF.oid && d.refobjsubid > 0 && matches!(d.deptype.as_str(), "a" | "i"));
        if let Some(edge) = &old {
            if edge.deptype == "i" {
                let table = w.read.require::<Class>(edge.refobjid)?;
                return Err(Error::IdentitySequenceOwner { sequence: seq.relname, table: table.relname });
            }
        }
        let dest = if let Some((class, column)) = target {
            if class.relowner != seq.relowner {
                return Err(Error::SequenceOwnership);
            }
            if class.relnamespace != seq.relnamespace {
                return Err(Error::SequenceNamespace);
            }
            if class.oid < Oid(FIRST) {
                return Err(Error::ProtectedSchema);
            }
            let attnum = w.read.attributes(class.oid)?.into_iter()
                .find(|a| a.attisdropped == 0 && a.attname == column)
                .ok_or_else(|| Error::UnknownAttribute(column.into(), class.relname))?.attnum;
            Some(ObjectAddress::column(class.oid, attnum)?)
        } else {
            None
        };
        if let Some(edge) = old {
            w.remove(&edge)?;
        }
        if let Some(dest) = dest {
            w.record_dependency(source, dest, DependencyKind::Auto)?;
        }
        Ok(())
    }

    pub fn own_sequences(&self, name: TableName<'_>, owners: &[(Oid, i64)]) -> Result<(), Error> {
        let writer = self.writer();
        let namespace = writer
            .read
            .namespace(name.schema)?
            .ok_or(Error::SchemaNotFound)?;
        let class = writer
            .read
            .class(name.table, namespace)?
            .ok_or(Error::TableNotFound)?;
        for &(sequence, attnum) in owners {
            let seq = writer.read.require::<Class>(sequence)?;
            let attr = writer
                .read
                .require::<Attribute>((i64::from(class.oid) << 16) | attnum)?;
            if seq.relnamespace != namespace || seq.relkind != "S" || attr.attisdropped != 0 {
                return Err(Error::InvalidCatalog);
            }
            writer.record_dependency(
                ObjectAddress::relation(sequence),
                ObjectAddress::column(class.oid, attnum)?,
                DependencyKind::Auto,
            )?;
        }
        Ok(())
    }

    pub fn stage_sequence(
        &self,
        name: TableName<'_>,
        ty: Oid,
        options: SequenceOptions,
        unlogged: bool,
    ) -> Result<Oid, Error> {
        let w = self.writer();
        let ns = w
            .read
            .namespace(name.schema)?
            .ok_or(Error::SchemaNotFound)?;
        let key = w.insert_sequence(
            self.actor,
            ns,
            name.table,
            if temporary_schema(name.schema) { "t" } else if unlogged { "u" } else { "p" },
            ty,
            options,
        )?;
        Ok(Oid(key.oid))
    }

    pub fn lock_sequence_for_drop(&self, name: TableName<'_>) -> Result<ObjectAddress, Error> {
        let class = self.lock_class(name, "S", catalog_storage::ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::relation(class.oid))
    }
}

impl Writer<'_> {
    fn insert_sequence(
        self,
        owner: Oid,
        namespace: Oid,
        name: &str,
        persistence: &str,
        ty: Oid,
        options: SequenceOptions,
    ) -> Result<SequenceKey, Error> {
        let oid = self.oid()?;
        let mut class = Class::relation(
            oid,
            name,
            namespace,
            LocalTabletId(0),
            "S",
            Oid::INVALID,
            3,
        );
        // Creation already acquired a fresh, non-transactional generation.
        class._generation = i64::from(oid);
        let key = class.sequence_key(self.read.db)?;
        class.relowner = owner;
        class.relpersistence = persistence.into();
        let sequence = Sequence {
            seqrelid: oid,
            seqtypid: ty,
            seqstart: options.start,
            _first: options.first,
            _reset_called: 0,
            seqincrement: options.increment,
            seqmin: options.min,
            seqmax: options.max,
            seqcache: options.cache,
            seqcycle: options.cycle.into(),
        };
        self.insert_with_defaults(&class, class.relnamespace)?;
        self.insert(&sequence)?;
        if !self.tx.initialize_sequence(key, options.first, false)? {
            return Err(Error::InvalidCatalog);
        }
        for attr in class.system_attributes().chain(sequence.attributes()?) {
            self.insert(&attr)?;
        }
        self.record_dependency(
            ObjectAddress::relation(oid),
            ObjectAddress::namespace(namespace),
            DependencyKind::Normal,
        )?;
        Ok(key)
    }
}
