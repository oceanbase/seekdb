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
use catalog_types::column_history::SequenceOptions;

pub struct SequenceReplacement {
    pub previous: TabletId,
    pub replacement: TabletId,
    pub allocated: u64,
}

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
    ) -> Result<Vec<SequenceReplacement>, Error> {
        let w = self.writer();
        let mut sequences = w.read.owned_sequences(ObjectAddress::relation(owner))?;
        sequences.sort_unstable_by_key(|seq| seq.oid);
        let mut replacements = Vec::new();
        for class in sequences {
            if class.relpersistence == persistence {
                continue;
            }
            self.lock_counter_relation(&class)?;
            replacements.push(self.copy_counter(class, persistence)?);
        }
        Ok(replacements)
    }

    pub fn stage_sequence_persistence(
        &self,
        name: TableName<'_>,
        unlogged: bool,
    ) -> Result<PersistenceChange, Error> {
        let class = self.persistence_target(name)?;
        if class.relkind != "S" {
            return Err(Error::WrongObjectType);
        }
        self.sequence_persistence(class, unlogged)
    }

    pub fn alter_sequence(
        &self,
        name: TableName<'_>,
        changes: &catalog_types::column_history::SequenceChanges,
    ) -> Result<PersistenceChange, Error> {
        use catalog_types::column_history::ColumnKind;
        let w = self.writer();
        let class = self.relation_target(w.read, name)?.ok_or(Error::TableNotFound)?;
        if class.relkind != "S" {
            return Err(Error::WrongObjectType);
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
        let mut old = before.specification();
        let mut called = false;
        if changes.restart.is_none() {
            let root = class.root(w.read.db)?;
            let allocated = self.tx.allocated_row_ids(root)?;
            if allocated != 0 {
                // Anchor the new counter at the last value produced using the old
                // increment. The next call advances using the new increment.
                let counter = crate::SequenceCounter::new(class.relname.clone(), root, old);
                old.first = match counter.value_at(allocated - 1) {
                    Ok(value) => value,
                    Err(Error::SequenceLimit { .. }) => {
                        let limit = if old.increment > 0 { old.max } else { old.min };
                        let distance = i128::from(limit) - i128::from(old.first);
                        limit - (distance % i128::from(old.increment)) as i64
                    }
                    Err(e) => return Err(e),
                };
                called = true;
            }
        }
        let options = changes.apply(ColumnKind::Signed(width), Some((ColumnKind::Signed(old_width), old)))
            .ok_or(Error::SequenceBounds)?;
        let after = Sequence {
            seqtypid: sql_types::SqlType::integer(width).ok_or(Error::InvalidCatalog)?.oid(),
            seqstart: options.start,
            seqincrement: options.increment,
            seqmin: options.min,
            seqmax: options.max,
            seqcycle: options.cycle.into(),
            _first: options.first,
            _reset_count: i64::from(called && class.relpersistence == "u"),
            ..before.clone()
        };
        if after != before {
            w.change(Some(&before), Some(&after))?;
        }
        let table = owner.map(|owner| self.publish_table_revision(&owner, &owner.relpersistence)).transpose()?;
        let persistence = class.relpersistence.clone();
        let replacement = self.replace_counter(class, &persistence, u64::from(called))?;
        Ok(PersistenceChange { table, sequences: vec![replacement] })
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
        let table = owner
            .map(|owner| self.publish_table_revision(&owner, &owner.relpersistence))
            .transpose()?;
        let counter = self.copy_counter(class, persistence)?;
        Ok(PersistenceChange {
            table,
            sequences: vec![counter],
        })
    }

    fn copy_counter(&self, class: Class, persistence: &str) -> Result<SequenceReplacement, Error> {
        let w = self.writer();
        let allocated = self.tx.allocated_row_ids(class.root(w.read.db)?)?;
        let before = w.read.require::<Sequence>(class.oid)?;
        // Preserve the full unsigned allocation count in the hidden
        // 64-bit field, including counters that have already cycled.
        let count = if persistence == "u" {
            allocated as i64
        } else {
            0
        };
        if before._reset_count != count {
            let after = Sequence {
                _reset_count: count,
                ..before.clone()
            };
            w.change(Some(&before), Some(&after))?;
        }
        self.replace_counter(class, persistence, allocated)
    }

    pub(super) fn restart_owned_sequences(
        &self,
        owners: impl Iterator<Item = Oid>,
    ) -> Result<Vec<SequenceReplacement>, Error> {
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
        sequences.into_values().map(|class| {
            let before = w.read.require::<Sequence>(class.oid)?;
            if before._first != before.seqstart || before._reset_count != 0 {
                let after = Sequence {
                    _first: before.seqstart,
                    _reset_count: 0,
                    ..before.clone()
                };
                w.change(Some(&before), Some(&after))?;
            }
            let persistence = class.relpersistence.clone();
            self.replace_counter(class, &persistence, 0)
        }).collect()
    }

    pub fn reset_unlogged_sequence(
        &self,
        name: TableName<'_>,
    ) -> Result<SequenceReplacement, Error> {
        let class = self.lock_class(name, "S", catalog_storage::ObjectLockMode::AccessExclusive)?;
        if class.relpersistence != "u" {
            return Err(Error::InvalidCatalog);
        }
        let seq = self.writer().read.require::<Sequence>(class.oid)?;
        self.replace_counter(class, "u", seq._reset_count as u64)
    }

    fn replace_counter(
        &self,
        class: Class,
        persistence: &str,
        allocated: u64,
    ) -> Result<SequenceReplacement, Error> {
        let w = self.writer();
        let previous = class.root(w.read.db)?;
        let replacement = self.new_tablets(1)?[0];
        let mut after = class.clone();
        after.relpersistence = persistence.into();
        after.relfilenode = w.read.db.local_tablet(replacement)?;
        after._revision = class._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        w.change(Some(&class), Some(&after))?;
        Ok(SequenceReplacement {
            previous,
            replacement,
            allocated,
        })
    }

    /// Preserve sequence identity across type changes. RESTART atomically
    /// swaps the counter root, so a rollback restores the previous position.
    pub fn revise_identities(
        &self,
        target: ColumnTarget<'_>,
        schema: &VersionedColumns,
        replacements: &std::collections::BTreeMap<Oid, TabletId>,
    ) -> Result<(Vec<ObjectAddress>, Vec<TabletId>), Error> {
        let mut released = Vec::new();
        let mut retired = Vec::new();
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
            let replacement = replacements.get(&id);
            if retained.is_some()
                && replacement.is_none()
                && old.definition.sql_type == new.definition.sql_type
            {
                continue;
            }
            let seq = w.read.require::<Class>(id)?;
            self.lock_counter_relation(&seq)?;
            if let Some(next) = retained {
                let before = w.read.require::<Sequence>(id)?;
                let mut after = before.clone();
                after.seqtypid = new
                    .definition
                    .sql_type.clone()
                    .ok_or(Error::InvalidCatalog)?
                    .oid();
                after.seqmin = next.options.min;
                after.seqmax = next.options.max;
                after._first = next.options.first;
                if replacement.is_some() {
                    after._reset_count = 0;
                }
                if before != after {
                    w.change(Some(&before), Some(&after))?;
                }
                let mut revised = seq.clone();
                revised._revision = seq._revision.checked_add(1).ok_or(Error::IdExhausted)?;
                if let Some(&tablet) = replacement {
                    retired.push(seq.root(w.read.db)?);
                    revised.relfilenode = w.read.db.local_tablet(tablet)?;
                }
                w.change(Some(&seq), Some(&revised))?;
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
        Ok((released, retired))
    }

    pub fn stage_identity_sequences(
        &self,
        name: TableName<'_>,
        schema: &VersionedColumns,
        tablets: &[TabletId],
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
        let mut roots = tablets.iter();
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
            let base = format!("{}_{}_seq", table.relname, column_name);
            let name = w.object_name(&table, &base, true, NameScope::Relation)?;
            let tablet = *roots.next().ok_or(Error::InvalidCatalog)?;
            let oid = w.insert_sequence(
                namespace,
                &name,
                tablet,
                &table.relpersistence,
                def.sql_type.clone().ok_or(Error::InvalidCatalog)?.oid(),
                identity.options,
            )?;
            created.push((
                def.storage.id,
                crate::SequenceCounter::new(name, tablet, identity.options),
            ));
            w.record_dependency(
                ObjectAddress::relation(oid),
                ObjectAddress::column(table.oid, (index + 1).try_into()?)?,
                DependencyKind::Internal,
            )?;
        }
        if roots.next().is_some() {
            return Err(Error::InvalidCatalog);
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

    pub fn alter_sequence_owner(
        &self,
        name: TableName<'_>,
        owner: Option<(TableName<'_>, &str)>,
    ) -> Result<(), Error> {
        use catalog_storage::ObjectLockMode::AccessExclusive;
        let w = self.writer();
        let target = if let Some((table, column)) = owner {
            let class = self.lock_definition(table, &["r", "p", "v"], AccessExclusive)?;
            let attr = w.read.attributes(class.oid)?.into_iter()
                .find(|a| a.attisdropped == 0 && a.attname == column)
                .ok_or_else(|| Error::UndefinedColumn(column.into()))?;
            Some((class, attr.attnum))
        } else {
            None
        };
        let seq = self.lock_class(name, "S", AccessExclusive)?;
        let source = ObjectAddress::relation(seq.oid);
        let old = w.read.outgoing(source)?.into_iter()
            .find(|d| d.refclassid == Class::DEF.oid && d.refobjsubid > 0 && matches!(d.deptype.as_str(), "a" | "i"));
        if let Some(edge) = &old {
            if edge.deptype == "i" {
                return Err(Error::UnsupportedConstraint);
            }
        }
        let dest = if let Some((class, attnum)) = target {
            if class.relowner != seq.relowner || class.relnamespace != seq.relnamespace {
                return Err(Error::SequenceOwnership);
            }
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
        tablet: TabletId,
        ty: Oid,
        options: SequenceOptions,
        unlogged: bool,
    ) -> Result<Oid, Error> {
        let w = self.writer();
        let ns = w
            .read
            .namespace(name.schema)?
            .ok_or(Error::SchemaNotFound)?;
        w.insert_sequence(
            ns,
            name.table,
            tablet,
            if temporary_schema(name.schema) { "t" } else if unlogged { "u" } else { "p" },
            ty,
            options,
        )
    }

    pub fn lock_sequence_for_drop(&self, name: TableName<'_>) -> Result<ObjectAddress, Error> {
        let class = self.lock_class(name, "S", catalog_storage::ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::relation(class.oid))
    }
}

impl Writer<'_> {
    fn insert_sequence(
        self,
        namespace: Oid,
        name: &str,
        tablet: TabletId,
        persistence: &str,
        ty: Oid,
        options: SequenceOptions,
    ) -> Result<Oid, Error> {
        let oid = self.oid()?;
        let mut class = Class::relation(
            oid,
            name,
            namespace,
            self.read.db.local_tablet(tablet)?,
            "S",
            Oid::INVALID,
            3,
        );
        class.relpersistence = persistence.into();
        let sequence = Sequence {
            seqrelid: oid,
            seqtypid: ty,
            seqstart: options.start,
            _first: options.first,
            _reset_count: 0,
            seqincrement: options.increment,
            seqmin: options.min,
            seqmax: options.max,
            seqcache: 1,
            seqcycle: options.cycle.into(),
        };
        self.insert(&class)?;
        self.insert(&sequence)?;
        for attr in class.system_attributes().chain(sequence.attributes()?) {
            self.insert(&attr)?;
        }
        self.record_dependency(
            ObjectAddress::relation(oid),
            ObjectAddress::namespace(namespace),
            DependencyKind::Normal,
        )?;
        Ok(oid)
    }
}
