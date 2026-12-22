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
use crate::IndexPart;

/// Promote an immediate primary key to the table's storage layout. A deferred
/// constraint must allow duplicate user keys until its constraint check, so it
/// still requires an independent unique index and a hidden row locator.
pub fn take_clustered_primary(
    schema: &mut VersionedColumns,
    indexes: &mut Vec<InlineIndex>,
) -> Result<Option<InlineIndex>, Error> {
    let Some(position) = indexes.iter().position(|i|
        i.primary && i.timing == crate::ConstraintTiming::Immediate
    ) else {
        return Ok(None);
    };
    if schema.primary_key().is_some() {
        return Err(Error::MultiplePrimaryKeys);
    }
    if schema.columns.first().is_none_or(|c| c.definition.visible) {
        return Err(Error::InvalidCatalog);
    }
    schema.columns.remove(0);
    let key = indexes.remove(position);
    for (slot, name) in key.columns.iter().enumerate() {
        let column = schema.columns.iter_mut().find(|c| c.definition.visible
            && c.lifetime.contains(schema.generation) && c.definition.name == *name)
            .ok_or_else(|| Error::MissingKeyColumn(String::from_utf8_lossy(name).into_owned()))?;
        if column.definition.key_position != 0 {
            return Err(Error::DuplicateColumn);
        }
        if column.definition.storage.virtual_only {
            return Err(Error::VirtualPrimary);
        }
        column.definition.nullable = false;
        column.definition.key_position = (slot + 1).try_into()?;
        column.lifetime.added = 0;
    }
    Ok(Some(key))
}

pub enum ConstraintTarget {
    NotNull(Vec<u8>, bool),
    Primary(ObjectAddress),
    Metadata(ObjectAddress),
    ForeignKey(ObjectAddress, Oid),
    Check(ObjectAddress, bool),
}

impl CatalogEdit<'_> {
    /// Look up the final, possibly disambiguated index name after staging.
    pub fn refresh_primary_name(&self, table: &mut crate::Table) -> Result<(), Error> {
        let read = self.writer().read;
        let entry = read.children::<IndexEntry>(Oid(2678), table.oid)?.into_iter()
            .find(|entry| entry.indisprimary != 0).ok_or(Error::InvalidCatalog)?;
        table.primary_name = Some(read.require::<Class>(entry.indexrelid)?.relname);
        table.primary_index_oid = Some(entry.indexrelid);
        Ok(())
    }

    pub fn constraint_target(
        &self,
        edit: ColumnTarget<'_>,
        name: &[u8],
    ) -> Result<ConstraintTarget, Error> {
        let reader = self.writer().read;
        let rel = edit.oid();
        let owner = reader
            .constraints(rel)?
            .into_iter()
            .find(|c| c.conname.as_bytes() == name)
            .ok_or(Error::ConstraintNotFound)?;
        if owner.coninhcount != 0 && !edit.inherited {
            return Err(Error::InheritedConstraint(
                owner.conname,
                edit.name().into(),
            ));
        }
        let address = ObjectAddress::constraint(owner.oid);
        match owner.contype.as_str() {
            "c" => return Ok(ConstraintTarget::Check(address, owner.connoinherit == 0)),
            "p" if reader.clustered_index(owner.conindid)? =>
            {
                return Ok(ConstraintTarget::Primary(address));
            }
            "f" => return Ok(ConstraintTarget::ForeignKey(address, owner.confrelid)),
            "p" | "u" | "x" => return Ok(ConstraintTarget::Metadata(address)),
            "n" => {}
            _ => return Err(Error::UnsupportedConstraint),
        }
        let attribute = reader.required_column(&owner)?;
        if attribute._key_position != 0 {
            return Err(Error::RequiredByPrimaryKey);
        }
        Ok(ConstraintTarget::NotNull(attribute.attname.into_bytes(), owner.connoinherit == 0))
    }

    pub fn allocate_index(
        &self,
        edit: &TableEdit,
        name: &[u8],
        constraint: bool,
        generated: bool,
    ) -> Result<(Oid, TabletId, Vec<u8>), Error> {
        let writer = self.writer();
        let name = writer.index_name(&edit.before, name, constraint, generated)?;
        let oid = writer.oid()?;
        Ok((oid, writer.read.db.root(oid), name))
    }

    pub fn add_constraint_index(
        &self,
        edit: &mut TableEdit,
        declaration: &InlineIndex,
        root: NewRelation,
    ) -> Result<(), Error> {
        if !declaration.unique {
            return Err(Error::UnsupportedConstraint);
        }
        let index = self.writer().define_inline_index(
            &edit.before,
            edit.table().schema(),
            declaration,
            root,
        )?;
        edit.add_index(index)
    }
}

impl Writer<'_> {
    fn index_name(
        self,
        class: &Class,
        name: &[u8],
        constraint: bool,
        generated: bool,
    ) -> Result<Vec<u8>, Error> {
        let base = std::str::from_utf8(name).map_err(|_| Error::InvalidCatalog)?;
        let scope = if constraint {
            NameScope::Both
        } else {
            NameScope::Relation
        };
        let name = self.object_name(class, base, generated, scope)?;
        Ok(name.into_bytes())
    }

    pub(super) fn define_inline_index(
        self,
        class: &Class,
        schema: &VersionedColumns,
        declaration: &InlineIndex,
        root: NewRelation,
    ) -> Result<Index, Error> {
        let name = self.index_name(
            class,
            &declaration.name,
            declaration.unique,
            declaration.generated,
        )?;
        let mut parts = Vec::new();
        for (i, key) in declaration.columns.iter().chain(&declaration.include).enumerate() {
            let column = schema
                .columns
                .iter()
                .find(|c| {
                    c.definition.visible
                        && c.lifetime.contains(schema.generation)
                        && c.definition.name == *key
                })
                .ok_or_else(|| Error::MissingKeyColumn(String::from_utf8_lossy(key).into_owned()))?;
            if column.definition.storage.virtual_only {
                return Err(if declaration.primary {
                    Error::VirtualPrimary
                } else if declaration.unique {
                    Error::VirtualUnique
                } else {
                    Error::VirtualIndex
                });
            }
            if i >= declaration.columns.len() {
                parts.push(IndexPart::Included(column.definition.storage.id));
                continue;
            }
            if !column.definition.data_type.supports_index_key() {
                return Err(Error::UnsupportedConstraint);
            }
            let part = IndexPart::Column(column.definition.storage.id, Default::default());
            if parts.contains(&part) {
                return Err(Error::DuplicateColumn);
            }
            parts.push(part);
        }
        let Some(IndexPart::Column(column, _)) = parts.first().cloned() else {
            return Err(Error::InvalidCatalog);
        };
        if parts.len() == 1 && !declaration.primary && !declaration.nulls_not_distinct {
            parts.clear();
        }
        Ok(Index {
            timing: declaration.timing,
            access: crate::IndexAccess::Btree,
            exclusion: false,
            oid: root.oid,
            name,
            tablet: root.tablet,
            unique: declaration.unique,
            nulls_not_distinct: declaration.nulls_not_distinct,
            primary: declaration.primary,
            column,
            predicate: None,
            ready: true, catalog_encoding: None,
            parts,
        })
    }

    pub(super) fn insert_column_index(
        self,
        class: &Class,
        schema: &VersionedColumns,
        index: &Index,
        constraint: bool,
    ) -> Result<(), Error> {
        // Dropped attributes retain their SQL attribute numbers. Hidden
        // storage keys, on the other hand, never receive one.
        let column = |id| {
            schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .enumerate()
                .find(|(_, c)| {
                    c.definition.storage.id == id && c.lifetime.contains(schema.generation)
                })
                .map(|(slot, column)| (slot + 1, column))
                .ok_or(Error::InvalidCatalog)
        };
        let mut keys = Vec::new();
        if index.parts.is_empty() {
            keys.push(column(index.column)?);
        }
        let mut key_count = keys.len();
        for part in &index.parts {
            if let IndexPart::Included(id) = part {
                keys.push(column(*id)?);
                continue;
            }
            key_count += 1;
            let IndexPart::Column(id, _) = part else {
                return Err(Error::InvalidCatalog);
            };
            keys.push(column(*id)?);
        }
        let name = std::str::from_utf8(&index.name).map_err(|_| Error::InvalidCatalog)?;
        let relation = Class::relation(
            index.oid,
            name,
            class.relnamespace,
            self.read.db.local_tablet(index.tablet)?,
            "i",
            Oid::INVALID,
            keys.len(),
        );
        let role = if index.primary {
            IndexRole::Primary { inherited: false }
        } else if constraint {
            IndexRole::Constraint
        } else if index.unique {
            IndexRole::Unique
        } else {
            IndexRole::Ordinary
        };
        self.add_index(class, relation, role, index.timing, index.nulls_not_distinct, key_count, &keys)
    }

    pub(super) fn add_primary(
        self,
        class: &Class,
        schema: &VersionedColumns,
        requested: Option<&str>,
        include: &[Vec<u8>],
        inherited: bool,
    ) -> Result<(), Error> {
        let base = requested
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}_pkey", class.relname));
        let name = self.object_name(class, &base, requested.is_none(), NameScope::Both)?;
        let mut keys = schema.primary_columns();
        let key_count = keys.len();
        if key_count == 0 || keys.iter().enumerate().any(|(position, (_, c))| {
            c.definition.key_position != (position + 1) as i64
        }) {
            return Err(Error::InvalidCatalog);
        }
        for name in include {
            let (slot, column) = schema.columns.iter().filter(|c| c.definition.visible).enumerate()
                .find(|(_, c)| c.lifetime.contains(schema.generation) && c.definition.name == *name)
                .ok_or_else(|| Error::MissingKeyColumn(String::from_utf8_lossy(name).into_owned()))?;
            if keys.iter().any(|(number, _)| *number == slot + 1) {
                return Err(Error::DuplicateColumn);
            }
            keys.push((slot + 1, column));
        }
        let index = Class::relation(
            self.oid()?,
            &name,
            class.relnamespace,
            LocalTabletId(0),
            "i",
            Oid::INVALID,
            keys.len(),
        );
        self.add_index(class, index, IndexRole::Primary { inherited }, Default::default(), false, key_count, &keys)
    }

    pub(super) fn add_index(
        self,
        base: &Class,
        mut index: Class,
        role: IndexRole,
        timing: crate::ConstraintTiming,
        nulls_not_distinct: bool,
        key_count: usize,
        keys: &[(usize, &catalog_types::native_table::VersionedColumn)],
    ) -> Result<(), Error> {
        let primary = matches!(role, IndexRole::Primary { .. });
        index.relowner = base.relowner;
        index.relpersistence.clone_from(&base.relpersistence);
        self.insert(&index)?;
        let mut numbers = Vec::new();
        let mut collations = Vec::new();
        let mut types = Vec::new();
        for (slot, (num, column)) in keys.iter().enumerate() {
            if column.definition.storage.virtual_only {
                return Err(if role == IndexRole::Constraint {
                    Error::VirtualUnique
                } else {
                    Error::VirtualIndex
                });
            }
            let attr =
                Attribute::new(index.oid, slot + 1, column)?.into_index(index.oid, slot + 1)?;
            if slot < key_count && attr.atttypid == Oid::CIRCLE {
                return Err(Error::NoOperatorClass("circle", "btree"));
            }
            self.insert(&attr)?;
            collations.push(attr.attcollation);
            types.push(if column.definition.data_type == catalog_types::column_history::ColumnKind::NamedEnum {
                Oid::ANYENUM
            } else {
                attr.atttypid
            });
            numbers.push(num.to_string());
        }
        self.insert(&IndexEntry {
            indexrelid: index.oid,
            indrelid: base.oid,
            indisexclusion: 0, indisunique: (role != IndexRole::Ordinary).into(),
            indisprimary: primary.into(),
            indisvalid: 1,
            indisclustered: 0,
            indisreplident: 0,
            indisready: 1,
            indislive: 1,
            indnatts: keys.len().try_into()?,
            indnkeyatts: key_count.try_into()?,
            indimmediate: (timing == crate::ConstraintTiming::Immediate).into(),
            indnullsnotdistinct: nulls_not_distinct.into(),
            indpred: None,
            indcollation: crate::records::argument_vector(&collations[..key_count]),
            indclass: IndexEntry::btree_classes(types.into_iter().take(key_count)),
            indoption: vec!["0"; key_count].join(" "),
            indkey: numbers.join(" "),
            indexprs: None,
            _column: match keys {
                _ if nulls_not_distinct => 0,
                [(_, column)] if !primary || column.definition.key_position == 1 =>
                    column.definition.storage.id.try_into()?,
                _ => 0,
            },
        })?;
        let columns = keys
            .iter()
            .map(|(num, _)| i16::try_from(*num))
            .collect::<Result<Vec<_>, _>>()?;
        if primary || role == IndexRole::Constraint {
            self.insert_key_constraint(
                base,
                &index,
                &columns,
                key_count,
                crate::index_keys::KeyConstraint {
                    timing,
                    oid: self.oid()?,
                    primary,
                    inherited: matches!(role, IndexRole::Primary { inherited: true }),
                    parent: Oid::INVALID,
                },
            )?;
        } else {
            for num in columns {
                self.record_dependency(
                    ObjectAddress::relation(index.oid),
                    ObjectAddress::column(base.oid, num.into())?,
                    DependencyKind::Auto,
                )?;
            }
        }
        Ok(())
    }
}
