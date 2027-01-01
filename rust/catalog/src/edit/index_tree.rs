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

//! A partitioned index owns a definition and inheritance links. Only
//! its leaves need storage, a backfill and a new tablet write revision.
mod attach;
use super::*;
use crate::index_keys::{KeyConstraint, TupleIndex};
use crate::{IndexPart, Relation};
use std::collections::{BTreeMap, BTreeSet};

pub struct IndexBuild {
    pub relation: Relation,
    pub indexes: Vec<Oid>,
}

#[derive(Clone, Copy, PartialEq)]
enum BuildMode {
    Recurse,
    Only,
    AttachTable,
}

impl BuildMode {
    fn create(only: bool) -> Self {
        if only { Self::Only } else { Self::Recurse }
    }
}

#[derive(Clone)]
struct Definition {
    timing: crate::ConstraintTiming,
    access: crate::IndexAccess,
    // A copied index comment belongs to the new root only.
    comment: Option<String>,
    // None for standalone indexes. The root has no parent constraint.
    constraint: Option<(bool, Oid)>,
    parent: Option<Oid>,
    unique: bool,
    nulls_not_distinct: bool,
    parts: Vec<IndexPart>,
    predicate: Option<Box<query::Expr>>,
}

impl Definition {
    fn stored(r: Reader<'_>, index: &IndexEntry, constraints: &[Constraint]) -> Result<Self, Error> {
        let stored = r.index_parts(index)?;
        Ok(Self {
            access: r.index_access(r.require::<Class>(index.indexrelid)?.relam, index)?,
            comment: None,
            timing: constraints.iter().find(|c| c.conindid == index.indexrelid && matches!(c.contype.as_str(), "p" | "u" | "x"))
                .map(Constraint::timing).unwrap_or_default(),
            constraint: constraints.iter()
                .find(|c| c.conindid == index.indexrelid && matches!(c.contype.as_str(), "p" | "u" | "x"))
                .map(|c| (c.contype == "p", c.oid)),
            parent: Some(index.indexrelid),
            unique: index.indisunique != 0,
            nulls_not_distinct: index.indnullsnotdistinct != 0,
            parts: stored.parts,
            predicate: stored.predicate,
        })
    }

    fn project(&self, reader: Reader<'_>, owner: Oid, target: Oid) -> Result<Self, Error> {
        let columns: BTreeMap<_, _> = reader
            .attributes(target)?
            .into_iter()
            .filter(|a| a.attisdropped == 0)
            .map(|a| (a.attname, a._id))
            .collect();
        let mut mapping = BTreeMap::new();
        for attr in reader.attributes(owner)? {
            if attr.attisdropped == 0 {
                let id = columns.get(&attr.attname).ok_or(Error::InvalidCatalog)?;
                mapping.insert(attr._id.try_into()?, (*id).try_into()?);
            }
        }
        let project = |value: &query::Expr| {
            query::codec::project_expression(target, value.clone(), &mapping, &reader.resolver())
                .map(Box::new)
                .map_err(|_| Error::InvalidCatalog)
        };
        let parts = self
            .parts
            .iter()
            .map(|part| {
                Ok(match part {
                    IndexPart::Column(id, order) => {
                        IndexPart::Column(*mapping.get(id).ok_or(Error::InvalidCatalog)?, *order)
                    }
                    IndexPart::Included(id) => {
                        IndexPart::Included(*mapping.get(id).ok_or(Error::InvalidCatalog)?)
                    }
                    IndexPart::Expression(expr, order) => IndexPart::expression(reader, target, *project(&expr.value)?, *order)?,
                })
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            access: self.access,
            comment: None,
            parts,
            predicate: self.predicate.as_deref().map(project).transpose()?,
            timing: self.timing,
            constraint: self.constraint,
            parent: self.parent,
            unique: self.unique,
            nulls_not_distinct: self.nulls_not_distinct,
        })
    }

    fn matches(&self, reader: Reader<'_>, index: &IndexEntry, explicit: bool) -> Result<bool, Error> {
        if index.indisunique != i64::from(self.unique)
            || (index.indisexclusion != 0) != self.exclusion()
            || (self.exclusion() && reader.index_access(crate::opclass::GIST, index)? != self.access)
            || index.indnullsnotdistinct != i64::from(self.nulls_not_distinct)
            || (index.indimmediate != 0) != (self.timing == crate::ConstraintTiming::Immediate)
            || (!explicit && self.constraint.is_some() && index.indisprimary != i64::from(self.primary()))
            || (index.indisready == 0 && index.indisvalid != 0)
            || index.indislive == 0
        {
            return Ok(false);
        }
        if !index.is_tuple() {
            return Ok(self.predicate.is_none()
                && self.parts == [IndexPart::Column(index._column.try_into()?, Default::default())]);
        }
        let stored = reader.index_parts(index)?;
        Ok(self.parts == stored.parts && self.predicate == stored.predicate)
    }

    fn exclusion(&self) -> bool {
        matches!(self.access, crate::IndexAccess::GistExclusion(_))
    }

    fn primary(&self) -> bool {
        self.constraint.is_some_and(|(primary, _)| primary)
    }

    fn name(&self, reader: Reader<'_>, base: &Class) -> Result<String, Error> {
        let attributes = reader.attributes(base.oid)?;
        let mut fields = Vec::new();
        for part in &self.parts {
            fields.push(match part {
                IndexPart::Column(id, _) | IndexPart::Included(id) => attributes
                    .iter()
                    .find(|a| a._id as u64 == *id && a.attisdropped == 0)
                    .ok_or(Error::InvalidCatalog)?
                    .attname
                    .as_str(),
                IndexPart::Expression(expr, _) => expr.name.as_ref(),
            });
        }
        if self.primary() {
            return Ok(format!("{}_pkey", base.relname));
        }
        let suffix = if self.exclusion() {
            "excl"
        } else if self.constraint.is_some() {
            "key"
        } else {
            "idx"
        };
        Ok(index_label(&base.relname, &fields, suffix))
    }

    fn validate_unique(&self, reader: Reader<'_>, base: &Class) -> Result<(), Error> {
        if (self.unique || self.exclusion()) && base.relkind == "p" {
            let partition = reader.require::<Partitioned>(base.oid)?;
            let attributes = reader.attributes(base.oid)?;
            let kind = if self.exclusion() { "EXCLUDE" } else if self.primary() { "PRIMARY KEY" } else { "UNIQUE" };
            for key in partition.partattrs.split_whitespace() {
                let number: i64 = key.parse().map_err(|_| Error::InvalidCatalog)?;
                if number == 0 {
                    return Err(Error::PartitionKeyExpression(kind));
                }
                let attr = attributes
                    .iter()
                    .find(|a| a.attnum == number)
                    .ok_or(Error::InvalidCatalog)?;
                let mut mismatch = None;
                let covered = self.parts.iter().enumerate().any(|(slot, part)| {
                    if !matches!(part, IndexPart::Column(id, options)
                        if *id == attr._id as u64 && options.collation.is_none()) {
                        return false;
                    }
                    if let crate::IndexAccess::GistExclusion(ops) = self.access {
                        mismatch = ops.operators().nth(slot);
                        return mismatch == Some(sql_types::postgres::ExclusionOperator::Equal);
                    }
                    true
                });
                if !covered {
                    if let Some(op) = mismatch {
                        return Err(Error::PartitionKeyOperator(attr.attname.clone(), op.symbol()));
                    }
                    return Err(Error::PartitionKeyMissing(kind, base.relname.clone(), attr.attname.clone()));
                }
            }
        }
        Ok(())
    }
}

/// SQL recreates the key on its defining parent. Child constraints and
/// indexes are derived from that declaration, including any new identities.
pub struct PartitionKeyRebuild {
    pub address: ObjectAddress,
    pub key: InlineIndex,
    pub constraint_comment: Option<String>,
    pub index_comment: Option<String>,
}

pub fn unique_index_name(table: &str, fields: &[&str]) -> String {
    index_label(table, fields, "key")
}

fn index_label(table: &str, fields: &[&str], suffix: &str) -> String {
    let mut names = std::collections::BTreeSet::new();
    let fields = fields.iter().map(|field| crate::index_keys::distinct_index_field(&mut names, field))
        .collect::<Vec<_>>().join("_");
    super::generated_name(table, &fields, suffix)
}

impl CatalogEdit<'_> {
    pub fn partition_key_rebuilds(
        &self,
        parent: ColumnTarget<'_>,
        target: &VersionedColumns,
    ) -> Result<Vec<PartitionKeyRebuild>, Error> {
        let read = self.writer().read;
        let mut rebuilds = Vec::new();
        let attributes = read.attributes(parent.oid())?;
        for key in read.children::<Constraint>(Oid(2665), parent.oid())? {
            if !matches!(key.contype.as_str(), "u" | "p") || key.conparentid != Oid::INVALID {
                continue;
            }
            let index = read.require::<IndexEntry>(key.conindid)?;
            let mut changed = false;
            let mut columns = Vec::new();
            for number in index.indkey.split_whitespace() {
                let number: i64 = number.parse().map_err(|_| Error::InvalidCatalog)?;
                let attr = attributes.iter().find(|a| a.attnum == number).ok_or(Error::InvalidCatalog)?;
                let Some(column) = target.columns.iter().find(|c| {
                    c.definition.storage.id == attr._id as u64 && c.lifetime.contains(target.generation)
                }) else {
                    // DROP COLUMN already owns the deletion of this constraint.
                    columns.clear();
                    break;
                };
                let prior = parent.schema().columns.iter()
                    .find(|c| c.definition.storage.id == column.definition.storage.id)
                    .ok_or(Error::InvalidCatalog)?;
                changed |= prior.definition.sql_type != column.definition.sql_type;
                columns.push(column.definition.name.clone());
            }
            if !changed || columns.is_empty() { continue; }
            let include = columns.split_off(usize::try_from(index.indnkeyatts)?);
            let address = ObjectAddress::constraint(key.oid);
            let description = |object: ObjectAddress| -> Result<Option<String>, Error> {
                Ok(read.get::<Description>(object.description_key())?.map(|row| row.description))
            };
            rebuilds.push(PartitionKeyRebuild {
                address,
                constraint_comment: description(address)?,
                index_comment: description(ObjectAddress::relation(key.conindid))?,
                key: InlineIndex {
                    timing: key.timing(),
                    include,
                    only: index.indisvalid == 0,
                    name: key.conname.into_bytes(),
                    columns,
                    unique: true,
                    nulls_not_distinct: index.indnullsnotdistinct != 0,
                    generated: false,
                    primary: key.contype == "p",
                },
            });
        }
        Ok(rebuilds)
    }

    pub fn choose_index_name(&self, name: TableName<'_>, fields: &[&str], exclusion: bool) -> Result<String, Error> {
        let table = self.lock_definition(name, &["r", "p"], catalog_storage::ObjectLockMode::Share)?;
        self.writer().object_name(&table, &index_label(&table.relname, fields, if exclusion { "excl" } else { "idx" }), true, NameScope::Relation)
    }

    pub fn copy_index(&self, target: TableName<'_>, source: Oid, comment: Option<&str>) -> Result<Vec<IndexBuild>, Error> {
        let root = self.lock_definition(target,&["r","p"],catalog_storage::ObjectLockMode::Share)?;
        let r = self.writer().read;
        let index = r.require::<IndexEntry>(source)?;
        if root.relkind == "r" && index.indisprimary != 0 && index.indimmediate != 0 {
            // LIKE selected the storage key before creating the new table.
            let primary = r.children::<IndexEntry>(Oid(2678), root.oid)?.into_iter()
                .find(|i| i.indisprimary != 0).ok_or(Error::InvalidCatalog)?;
            if comment.is_some() {
                self.writer().set_comment(ObjectAddress::relation(primary.indexrelid), comment)?;
            }
            return Ok(Vec::new());
        }
        let mut keys = r.index_parts(&index)?;
        if !index.is_tuple() {
            keys.parts.push(IndexPart::Column(index._column.try_into()?, Default::default()));
        }
        let constraint = r.children::<Constraint>(Oid(2665),index.indrelid)?.into_iter()
            .find(|c| c.conindid == source && matches!(c.contype.as_str(), "p" | "u" | "x"))
            .map(|c| (c.contype == "p", c.timing()));
        let mut definition = Definition {
            timing: constraint.map(|(_, timing)| timing).unwrap_or_default(),
            access: r.index_access(r.require::<Class>(source)?.relam, &index)?,
            comment: None,
            parent: None,
            constraint: constraint.map(|(primary, _)| (primary, Oid::INVALID)),
            unique: index.indisunique != 0,
            nulls_not_distinct: index.indnullsnotdistinct != 0,
            parts: keys.parts,
            predicate: keys.predicate,
        }.project(r,index.indrelid,root.oid)?;
        definition.comment = comment.map(str::to_owned);
        self.build_indexes(root, vec![definition], None, BuildMode::Recurse)
    }

    pub fn create_index_tree(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        index_name: &[u8],
        access: crate::IndexAccess,
        only: bool,
        unique: bool,
        nulls_not_distinct: bool,
        parts: Vec<IndexPart>,
        predicate: Option<Box<query::Expr>>,
    ) -> Result<Vec<IndexBuild>, Error> {
        let root = self.lock_class(name, "p", catalog_storage::ObjectLockMode::Share)?;
        if root.oid != expected.oid || root._revision as u64 != expected.revision.get() {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        let requested = std::str::from_utf8(index_name).map_err(|_| Error::InvalidCatalog)?;
        let definition = Definition {
            access,
            comment: None,
            timing: Default::default(),
            constraint: matches!(access, crate::IndexAccess::GistExclusion(_)).then_some((false, Oid::INVALID)),
            parent: None,
            unique: unique && !matches!(access, crate::IndexAccess::GistExclusion(_)),
            nulls_not_distinct,
            parts,
            predicate,
        };
        self.build_indexes(root, vec![definition], Some(requested), BuildMode::create(only))
    }

    pub fn create_key_tree(
        &self,
        name: TableName<'_>,
        key: &InlineIndex,
    ) -> Result<Vec<IndexBuild>, Error> {
        let root = self.lock_class(name, "p", catalog_storage::ObjectLockMode::Share)?;
        let w = self.writer();
        if !key.unique {
            return Err(Error::UnsupportedConstraint);
        }
        // Even an empty partition tree can have a stored projection of
        // _rowid. No leaf rewrite will check it when the tree is empty.
        if key.primary && key.timing == crate::ConstraintTiming::Immediate {
            w.read.check_rowid_dependencies(root.oid)?;
        }
        let attributes = w.read.attributes(root.oid)?;
        let mut parts = Vec::new();
        for column in &key.columns {
            let attr = attributes
                .iter()
                .find(|a| a.attisdropped == 0 && a.attname.as_bytes() == column)
                .ok_or(Error::MissingColumn)?;
            let part = IndexPart::Column(attr._id.try_into()?, Default::default());
            if parts.contains(&part) {
                return Err(Error::DuplicateColumn);
            }
            parts.push(part);
        }
        for name in &key.include {
            let attr = attributes.iter().find(|a| a.attisdropped == 0 && a.attname.as_bytes() == name)
                .ok_or(Error::MissingColumn)?;
            parts.push(IndexPart::Included(attr._id.try_into()?));
        }
        let requested = std::str::from_utf8(&key.name).map_err(|_| Error::InvalidCatalog)?;
        let requested = w.object_name(&root, requested, key.generated, NameScope::Both)?;
        let definition = Definition {
            access: crate::IndexAccess::Btree,
            comment: None,
            timing: key.timing,
            constraint: Some((key.primary, Oid::INVALID)),
            parent: None,
            unique: true,
            nulls_not_distinct: key.nulls_not_distinct,
            parts,
            predicate: None,
        };
        self.build_indexes(root, vec![definition], Some(&requested), BuildMode::create(key.only))
    }

    /// Project an immediate parent key by SQL names. A new partition may have
    /// different storage IDs and does not inherit dropped attributes.
    pub fn leaf_primary(&self, edit: &crate::PartitionEdit) -> Result<Option<InlineIndex>, Error> {
        let read = self.writer().read;
        let Some(index) = read.children::<IndexEntry>(Oid(2678), edit.parent.oid)?.into_iter()
            .find(|i| i.indisprimary != 0 && i.indimmediate != 0) else {
                return Ok(None);
            };
        Ok(Some(self.copy_primary(&index)?))
    }

    pub(super) fn copy_primary(&self, index: &IndexEntry) -> Result<InlineIndex, Error> {
        let attributes = self.writer().read.attributes(index.indrelid)?;
        let mut columns = Vec::new();
        for number in index.indkey.split_ascii_whitespace() {
            let slot = number.parse::<usize>().map_err(|_| Error::InvalidCatalog)?
                .checked_sub(1).ok_or(Error::InvalidCatalog)?;
            let attr = attributes.get(slot).filter(|a| a.attisdropped == 0).ok_or(Error::InvalidCatalog)?;
            columns.push(attr.attname.as_bytes().to_vec());
        }
        let count = usize::try_from(index.indnkeyatts)?;
        if count > columns.len() {
            return Err(Error::InvalidCatalog);
        }
        Ok(InlineIndex {
            timing: crate::ConstraintTiming::Immediate,
            include: columns.split_off(count),
            columns,
            only: false,
            name: Vec::new(),
            generated: true,
            primary: true,
            unique: true,
            nulls_not_distinct: false,
        })
    }

    pub fn check_partition_primary(&self, edit: &crate::PartitionEdit, child: &str) -> Result<(), Error> {
        let constraints = self.writer().read.children::<Constraint>(Oid(2665), edit.parent.oid)?;
        if constraints.iter().any(|key| key.contype == "p") {
            return Err(Error::PartitionPrimaryConflict(child.into()));
        }
        Ok(())
    }

    /// Reopen after staging membership so both the new descriptor and
    /// the actual child attribute numbers are visible to the expression codec.
    pub fn inherit_indexes(&self, child: TableName<'_>) -> Result<Vec<IndexBuild>, Error> {
        let r = self.writer().read;
        let ns = r.namespace(child.schema)?.ok_or(Error::SchemaNotFound)?;
        let class = r.class(child.table, ns)?.ok_or(Error::TableNotFound)?;
        let parent = r.partition_link(class.oid)?.inhparent;
        let mut definitions = Vec::new();
        let constraints = r.children::<Constraint>(Oid(2665), parent)?;
        for index in r.children::<IndexEntry>(Oid(2678), parent)? {
            let original = Definition::stored(r, &index, &constraints)?;
            definitions.push(original.project(r, parent, class.oid)?);
        }
        if definitions.is_empty() {
            return Ok(Vec::new());
        }
        self.build_indexes(class, definitions, None, BuildMode::AttachTable)
    }

    fn build_indexes(
        &self,
        root: Class,
        definitions: Vec<Definition>,
        requested: Option<&str>,
        mode: BuildMode,
    ) -> Result<Vec<IndexBuild>, Error> {
        let w = self.writer();
        let mut pending = vec![(root, definitions, requested)];
        let mut visited = BTreeSet::new();
        let mut builds = Vec::new();
        while let Some((base, definitions, requested)) = pending.pop() {
            if !visited.insert(base.oid) {
                return Err(Error::InvalidCatalog);
            }
            let mut descendants = Vec::new();
            let incomplete = mode == BuildMode::Only && !w.read.children::<Inheritance>(Oid(2187), base.oid)?.is_empty();
            let mut leaf = if base.relkind == "r" {
                let ns = w.read.require::<Namespace>(base.relnamespace)?;
                Some(self.open_locked(base.clone(), &ns.nspname)?)
            } else {
                None
            };
            let mut candidates = if requested.is_none() {
                w.read.children::<IndexEntry>(Oid(2678), base.oid)?
            } else {
                Vec::new()
            };
            let constraints = w.read.children::<Constraint>(Oid(2665), base.oid)?;
            let mut indexes = Vec::new();
            for mut definition in definitions {
                definition.validate_unique(w.read, &base)?;
                // A detached index retains its own storage and any lower-level
                // index partitions. Reuse it at most once in this operation.
                if let Some(parent) = definition.parent {
                    let mut found = None;
                    for (pos, candidate) in candidates.iter().enumerate() {
                        // ATTACH PARTITION must provide complete indexes for
                        // its parent, even if a matching partial tree exists.
                        if mode == BuildMode::AttachTable && candidate.indisvalid == 0 {
                            continue;
                        }
                        if !definition.matches(w.read, candidate, false)? {
                            continue;
                        }
                        let before = w.read.require::<Class>(candidate.indexrelid)?;
                        let owner = constraints.iter().find(|c| {
                            c.conindid == before.oid && matches!(c.contype.as_str(), "p" | "u" | "x")
                        });
                        if before.relispartition == 0
                            && before.relam == definition.access.oid()
                            && (definition.constraint.is_none() || owner.is_some())
                        {
                            found = Some((pos, before));
                            break;
                        }
                    }
                    if let Some((pos, before)) = found {
                        let reused = candidates.remove(pos);
                        if let Some((_, parent)) = definition.constraint {
                            let old = constraints
                                .iter()
                                .find(|c| c.conindid == before.oid)
                                .ok_or(Error::InvalidCatalog)?;
                            w.attach_key(old, parent)?;
                        }
                        let mut next = before.clone();
                        w.link_index(&mut next, base.oid, parent)?;
                        w.change(Some(&before), Some(&next))?;
                        if reused.indisvalid == 0 {
                            w.refresh_index_ancestors(parent)?;
                        }
                        continue;
                    }
                }
                if definition.primary() && constraints.iter().any(|c| c.contype == "p") {
                    return Err(Error::PartitionPrimaryConflict(base.relname.clone()));
                }
                let scope = if definition.constraint.is_some() {
                    NameScope::Both
                } else {
                    NameScope::Relation
                };
                let name = match requested {
                    Some(name) => w.object_name(&base, name, false, NameScope::Relation)?,
                    None => w.object_name(&base, &definition.name(w.read, &base)?, true, scope)?,
                };
                let id = w.oid()?;
                let tablet = if let Some(edit) = &mut leaf {
                    // ATTACH PARTITION and LIKE can backfill stored keys
                    // without going through CREATE INDEX binding.
                    self.resolver().require_index_functions(&definition.parts)?;
                    let tablet = w.read.db.root(id);
                    let column = match definition.parts.first() {
                        Some(IndexPart::Column(id, _)) => *id,
                        _ => 0,
                    };
                    if edit.table.index_owner.is_none() && (definition.predicate.is_some()
                        || definition.parts.iter().any(|key| matches!(key, IndexPart::Expression(..)))) {
                        edit.table.index_owner = Some(w.read.resolver().user_name(base.relowner)?);
                    }
                    edit.add_index(Index {
                        timing: definition.timing,
                        access: definition.access,
                        exclusion: definition.exclusion(),
                        primary: definition.primary(),
                        parts: definition.parts.clone(),
                        predicate: definition.predicate.clone(),
                        oid: id,
                        tablet,
                        name: name.as_bytes().to_vec(),
                        unique: definition.unique || definition.exclusion(),
                        nulls_not_distinct: definition.nulls_not_distinct,
                        column,
                        valid: true, catalog_encoding: None,
                    })?;
                    indexes.push(id);
                    Some(tablet)
                } else {
                    None
                };
                let constraint = if let Some((primary, parent)) = definition.constraint {
                    Some(KeyConstraint {
                        timing: definition.timing,
                        oid: w.oid()?,
                        primary,
                        inherited: parent != Oid::INVALID,
                        parent,
                    })
                } else {
                    None
                };
                let refs = w.write_tuple_index(
                    &base,
                    TupleIndex {
                        timing: definition.timing,
                        access: definition.access,
                        exclusion: definition.exclusion(),
                        valid: !incomplete,
                        constraint,
                        id,
                        name: &name,
                        tablet,
                        unique: definition.unique,
                        nulls_not_distinct: definition.nulls_not_distinct,
                        parts: &definition.parts,
                        predicate: definition.predicate.as_deref(),
                        parent: definition.parent,
                    },
                )?;
                self.lock_references(&refs)?;
                if let Some(text) = definition.comment.take() {
                    w.set_comment(ObjectAddress::relation(id), Some(&text))?;
                }
                definition.parent = Some(id);
                definition.constraint = constraint.map(|key| (key.primary, key.oid));
                descendants.push(definition);
            }
            if descendants.is_empty() {
                continue;
            }
            let mut next = base.clone();
            next.relhasindex = 1;
            if descendants.iter().any(|i| i.timing != crate::ConstraintTiming::Immediate) {
                next.relhastriggers = 1;
            }
            next._revision = base._revision.checked_add(1).ok_or(Error::IdExhausted)?;
            w.change(Some(&base), Some(&next))?;
            if let Some(mut edit) = leaf {
                edit.advance_revision()?;
                builds.push(IndexBuild {
                    relation: edit.table().clone().into_descriptor()?.in_schema(&edit.namespace),
                    indexes,
                });
            } else if mode != BuildMode::Only {
                for link in w.read.children::<Inheritance>(Oid(2187), base.oid)? {
                    let child = self.lock_child(link.inhrelid, catalog_storage::ObjectLockMode::Share)?;
                    let projected = descendants
                        .iter()
                        .map(|d| d.project(w.read, base.oid, child.oid))
                        .collect::<Result<_, _>>()?;
                    pending.push((child, projected, None));
                }
            }
        }
        Ok(builds)
    }

    pub(super) fn detach_indexes(&self, id: Oid) -> Result<(), Error> {
        let w = self.writer();
        for old in w.read.children::<Constraint>(Oid(2665), id)? {
            if old.conparentid == Oid::INVALID || !matches!(old.contype.as_str(), "p" | "u" | "x") {
                continue;
            }
            let mut next = old.clone();
            next.conparentid = Oid::INVALID;
            next.conislocal = 1;
            next.coninhcount = 0;
            for dep in w.read.outgoing(ObjectAddress::constraint(old.oid))? {
                if matches!(dep.deptype.as_str(), "P" | "S") {
                    w.remove(&dep)?;
                }
            }
            w.change(Some(&old), Some(&next))?;
        }
        for index in w.read.children::<IndexEntry>(Oid(2678), id)? {
            let before = w.read.require::<Class>(index.indexrelid)?;
            if before.relispartition == 0 {
                continue;
            }
            w.remove(&w.read.partition_link(before.oid)?)?;
            for dep in w.read.outgoing(ObjectAddress::relation(before.oid))? {
                if matches!(dep.deptype.as_str(), "P" | "S") {
                    w.remove(&dep)?;
                }
            }
            let mut next = before.clone();
            next.relispartition = 0;
            w.change(Some(&before), Some(&next))?;
        }
        Ok(())
    }
}
