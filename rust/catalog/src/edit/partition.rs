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

//! Parent descriptors have no storage root. A leaf owns one ordinary
//! table and an automatic dependency on its parent.
use super::*;
use crate::partition::{Bound, PartitionMap, Strategy};

pub struct PartitionEdit {
    pub(super) inherited: bool,
    pub(super) parent: Class,
    pub schema: VersionedColumns,
    pub map: PartitionMap,
}

impl CatalogEdit<'_> {
    pub fn stage_parent(
        &self,
        name: TableName<'_>,
        schema: &VersionedColumns,
        not_null: &[NotNullName],
        membership: Option<(&PartitionEdit, &Bound)>,
    ) -> Result<catalog_types::Table, Error> {
        let w = self.writer();
        let attrs = schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .count();
        if schema.primary_key().is_some() {
            return Err(Error::InvalidPartition);
        }
        self.validate_and_lock_columns(None, schema)?;
        let mut class = Class::relation(
            w.oid()?,
            name.table,
            w.read
                .namespace(name.schema)?
                .ok_or(Error::SchemaNotFound)?,
            LocalTabletId(0),
            "p",
            w.oid()?,
            attrs,
        );
        class.relowner = self.actor;
        if temporary_schema(name.schema) {
            class.relpersistence = "t".into();
        }
        let inherited = if let Some((owner, bound)) = membership {
            w.inherit(&owner.parent, &mut class, bound)?;
            Some(self.inherited_requirements(owner)?)
        } else {
            None
        };
        w.insert_relation(&class)?;
        self.write_attributes(&class, schema, not_null, inherited.as_deref())?;
        let codec =
            row_store::RowCodec::new(schema.clone())
                .map_err(|_| Error::InvalidCatalog)?;
        let version = RelationVersion {
            oid: class.oid,
            revision: std::num::NonZeroU64::new(class._revision.try_into()?)
                .ok_or(Error::InvalidCatalog)?,
        };
        Ok(crate::relation::binding_metadata(
            name.schema,
            version,
            &codec,
        ))
    }

    /// The parent attributes must already be visible to the expression codec.
    pub fn stage_partition_key(
        &self,
        table: &catalog_types::Table,
        schema: &VersionedColumns,
        strategy: Strategy,
        keys: Vec<crate::partition::Key>,
    ) -> Result<(), Error> {
        let w = self.writer();
        if keys.is_empty() || keys.len() > 32 || (strategy == Strategy::List && keys.len() != 1) {
            return Err(Error::InvalidPartition);
        }
        let mut numbers = Vec::with_capacity(keys.len());
        let mut expressions = Vec::new();
        let mut inputs = None::<Vec<u64>>;
        let referenced = keys.iter().map(|key| key.class).filter(|oid| *oid >= Oid(crate::FIRST))
            .collect::<std::collections::BTreeSet<_>>();
        for class in referenced {
            self.lock_operator_class(class, catalog_storage::ObjectLockMode::AccessShare)?;
            w.record_dependency(ObjectAddress::relation(table.id), ObjectAddress::opclass(class), DependencyKind::Normal)?;
        }
        let mut classes = Vec::new();
        let mut collations = Vec::new();
        for crate::partition::Key { expression: key, class, collation } in keys {
            classes.push(class.to_string());
            collations.push(collation.to_string());
            let logical = key.sql_type().ok_or(Error::InvalidPartition)?;
            let ty = match logical.base_type().builtin() {
                Some(ty) => ty,
                None => {
                    crate::partition::RecordOrder::load(w.read, logical.oid())?;
                    Oid::RECORD
                }
            };
            if !matches!(
                ty,
                Oid::INT2
                    | Oid::INT4
                    | Oid::INT8
                    | Oid::DATE
                    | Oid::BOOL
                    | Oid::TEXT
                    | Oid::BPCHAR
                    | Oid::VARCHAR
                    | Oid::NUMERIC_ARRAY
                    | Oid::FLOAT4_ARRAY
                    | Oid::FLOAT8_ARRAY
            ) && !(matches!(ty, Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8 | Oid::TIMESTAMP | Oid::MONEY | Oid::RECORD | Oid::INT4_RANGE | Oid::INT2_ARRAY | Oid::INT4_ARRAY
                | Oid::OID_ARRAY | Oid::TEXT_ARRAY) && strategy != Strategy::Hash)
            {
                return Err(Error::UnsupportedConstraint);
            }
            if let query::Expr::Column(query::ColumnRef::Column(var)) = &key {
                let id = var.catalog_id().ok_or(Error::InvalidPartition)?.0;
                let slot = table
                    .columns
                    .iter()
                    .position(|c| c.id == id)
                    .ok_or(Error::InvalidPartition)?;
                numbers.push(slot + 1);
            } else {
                let ids = inputs.get_or_insert_with(|| {
                    schema
                        .columns
                        .iter()
                        .filter(|c| c.lifetime.contains(schema.generation))
                        .map(|c| c.definition.storage.id)
                        .collect()
                });
                // A procedural block is type-checked against its declared
                // result at call time. DDL only needs its bound signature.
                let compiler = w.read.compiler.ok_or(Error::UnsupportedConstraint)?;
                if !matches!(&key, query::Expr::Call { sql: Some(def), .. }
                    if def.language.is_procedural() && matches!(def.body, query::FunctionBody::Block { .. }))
                {
                    compiler(&key, ids)?;
                }
                numbers.push(0);
                expressions.push(key);
            }
        }
        // A partition key column is an internal component of the table.
        // Indirect CASCADE through its type must therefore reach the owner.
        // Each direct key generates one row, independently of the set of
        // column references collected across all expression keys.
        let mut columns: Vec<_> = numbers.iter().copied().filter(|n| *n != 0).collect();
        let partexprs = if expressions.is_empty() {
            None
        } else {
            // Whole-row references depend on the row type, not on each
            // field independently. Explicit ROW constructors keep column edges.
            let specific = if expressions.iter().any(|e| matches!(e,
                query::Expr::Call { function: query::Function::WholeRow(..), .. })) {
                let named: Vec<_> = expressions.iter().filter(|e| !matches!(e,
                    query::Expr::Call { function: query::Function::WholeRow(..), .. })).cloned().collect();
                Some(if named.is_empty() {
                    Default::default()
                } else {
                    query::codec::expression_references(table.id, named, &w.read.resolver())
                        .map_err(|_| Error::InvalidCatalog)?.relations.remove(&table.id).unwrap_or_default()
                })
            } else {
                None
            };
            let mut refs = query::codec::References::default();
            let data = crate::expression::store_expressions(
                &w.read.resolver(), table.id, expressions, &mut refs,
            )?;
            // Local columns have internal edges to their owner below.
            // References to other rows and fields are ordinary dependencies.
            let local = refs.relations.remove(&table.id);
            self.lock_references(&refs)?;
            let owner = ObjectAddress::relation(table.id);
            for edge in crate::DependencyEdge::references(owner, &refs, None)? {
                w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
            }
            if let Some(attrs) = specific.as_ref().or(local.as_ref()) {
                for &number in attrs {
                    columns.push(usize::try_from(number)?);
                }
            }
            data
        };
        for number in columns {
            w.record_dependency(
                ObjectAddress::column(table.id, number.try_into()?)?,
                ObjectAddress::relation(table.id),
                DependencyKind::Internal,
            )?;
        }
        w.insert(&Partitioned {
            partrelid: table.id,
            partstrat: strategy.code().into(),
            partnatts: numbers.len().try_into()?,
            partdefid: Oid::INVALID,
            partclass: classes.join(" "),
            partcollation: collations.join(" "),
            partattrs: numbers
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(" "),
            partexprs,
        })?;
        Ok(())
    }

    pub fn lock_parent(&self, name: TableName<'_>) -> Result<PartitionEdit, Error> {
        let parent = self
            .lock_class(name, "p", catalog_storage::ObjectLockMode::AccessExclusive)
            .map_err(|e| match e {
                Error::WrongObjectType => Error::NotPartitioned(name.table.to_owned()),
                other => other,
            })?;
        self.check_no_detach(&parent)?;
        self.open_parent(parent)
    }

    pub(super) fn open_parent(&self, parent: Class) -> Result<PartitionEdit, Error> {
        let r = self.writer().read;
        let schema = r.column_schema(&parent)?;
        Ok(PartitionEdit {
            inherited: false,
            map: r.partition_map(&parent, &schema)?,
            schema,
            parent,
        })
    }

    pub fn lock_default(&self, edit: &PartitionEdit) -> Result<Vec<TableEdit>, Error> {
        let Some(id) = edit.map.default else {
            return Ok(Vec::new());
        };
        let class = self.lock_child(id, catalog_storage::ObjectLockMode::AccessExclusive)?;
        Ok(self
            .lock_descendants(class, catalog_storage::ObjectLockMode::AccessExclusive)?
            .tables)
    }

    pub fn stage_partition(
        &self,
        edit: &PartitionEdit,
        name: TableName<'_>,
        bound: &Bound,
        definition: TableDefinition<'_>,
        tablets: &[NewRelation],
    ) -> Result<(), Error> {
        if definition.schema.primary_key().is_some() {
            self.writer().read.check_rowid_dependencies(edit.parent.oid)?;
        }
        let inherited = self.inherited_requirements(edit)?;
        self.insert_table(
            name,
            definition,
            tablets,
            Some((&edit.parent, bound, &inherited)),
        )?;
        Ok(())
    }

    pub fn lock_partition_tree(&self, name: TableName<'_>) -> Result<Option<Oid>, Error> {
        let r = self.writer().read;
        let Some(ns) = r.namespace(name.schema)? else {
            return Ok(None);
        };
        let Some(class) = r.class(name.table, ns)? else {
            return Ok(None);
        };
        if class.relkind == "p" {
            let c = self.lock_class(name, "p", catalog_storage::ObjectLockMode::AccessExclusive)?;
            return Ok(Some(c.oid));
        }
        Ok(None)
    }
}

impl PartitionEdit {
    pub fn validate_child_namespace(&self, schema: &str) -> Result<(), Error> {
        self.validate_persistence(temporary_schema(schema), "create")
    }

    fn validate_persistence(&self, temporary: bool, action: &'static str) -> Result<(), Error> {
        if temporary != (self.parent.relpersistence == "t") {
            let (child_kind, parent_kind) = if temporary {
                ("temporary", "permanent")
            } else {
                ("permanent", "temporary")
            };
            return Err(Error::PartitionPersistence {
                action,
                child_kind,
                parent_kind,
                name: self.parent.relname.clone(),
            });
        }
        Ok(())
    }
}

impl Writer<'_> {
    pub(super) fn inherit(
        self,
        parent: &Class,
        child: &mut Class,
        bound: &Bound,
    ) -> Result<(), Error> {
        child.relispartition = 1;
        child.relpartbound = Some(serde_json::to_string(bound).map_err(|_| Error::InvalidCatalog)?);
        self.insert(&Inheritance::link(child.oid, parent.oid, 1))?;
        self.record_dependency(
            ObjectAddress::relation(child.oid),
            ObjectAddress::relation(parent.oid),
            DependencyKind::Auto,
        )?;
        let mut next = parent.clone();
        next.relhassubclass = 1;
        next._revision = next._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        self.change(Some(parent), Some(&next))?;
        if *bound == Bound::Default {
            let old = self.read.require::<Partitioned>(parent.oid)?;
            let new = Partitioned {
                partdefid: child.oid,
                ..old.clone()
            };
            self.change(Some(&old), Some(&new))?;
        }
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn ancestor_maps(
        &self,
        edit: &PartitionEdit,
        codec: &row_store::RowCodec,
    ) -> Result<Vec<(Oid, PartitionMap)>, Error> {
        self.writer().read.ancestor_maps(&edit.parent, codec)
    }

    /// Only the subtree root changes membership. All physical descendants
    /// receive a new revision because their effective constraints change.
    pub fn stage_membership(
        &self,
        parent: &PartitionEdit,
        child: &mut LockedTree,
        bound: Option<&Bound>,
        finalizing: bool,
    ) -> Result<(), Error> {
        let w = self.writer();
        let (before, schema) = if let Some(branch) = child.parents.first() {
            (&branch.parent, &branch.schema)
        } else {
            let leaf = child.tables.first().ok_or(Error::InvalidCatalog)?;
            (&leaf.before, leaf.table.schema())
        };
        let id = before.oid;
        let mut next = before.clone();
        if let Some(bound) = bound {
            if parent.parent.oid == id || child.owners.contains_key(&parent.parent.oid) {
                return Err(Error::InheritanceCycle {
                    child: before.relname.clone(),
                    parent: parent.parent.relname.clone(),
                });
            }
            if before.relispartition != 0 {
                return Err(Error::PartitionMembership(format!(
                    r#""{}" is already a partition"#, before.relname,
                )));
            }
            if before.reloftype != Oid::INVALID {
                return Err(Error::PartitionMembership("cannot attach a typed table as partition".into()));
            }
            if !w.read.inheritance_links(id)?.is_empty() {
                return Err(Error::PartitionMembership("cannot attach inheritance child as partition".into()));
            }
            // A partitioned subtree may be attached as a unit, but ordinary
            // descendants cannot silently turn into declarative partitions.
            if before.relkind == "r" && !w.read.children::<Inheritance>(Oid(2187), id)?.is_empty() {
                return Err(Error::PartitionMembership("cannot attach inheritance parent as partition".into()));
            }
            if let Some(column) = schema.columns.iter().find(|c|
                c.lifetime.contains(schema.generation) && c.definition.identity.is_some()
            ) {
                return Err(Error::PartitionIdentity {
                    table: before.relname.clone(),
                    column: String::from_utf8_lossy(&column.definition.name).into_owned(),
                });
            }
            if child.tables.iter().any(|leaf| leaf.table.schema().primary_key().is_some()) {
                w.read.check_rowid_dependencies(parent.parent.oid)?;
            }
            self.check_child_triggers(before, true)?;
            parent.validate_persistence(before.relpersistence == "t", "attach")?;
            parent.map.validate(bound)?;
            for key in w.read.children::<Constraint>(Oid(2665), parent.parent.oid)? {
                if key.contype != "f" { continue; }
                if key.confrelid == id {
                    return Err(Error::PartitionMembership(format!(
                        r#"cannot attach table "{}" as a partition because it is referenced by foreign key "{}""#,
                        before.relname, key.conname,
                    )));
                }
                if let Some(target) = child.tables.iter().map(|t| &t.before)
                    .chain(child.parents.iter().map(|p| &p.parent)).find(|c| c.oid == key.confrelid) {
                    return Err(Error::ActiveRelation("ALTER TABLE", target.relname.clone()));
                }
            }
            crate::partition::AttributeMap::validate(
                &parent.schema,
                schema,
                &parent.parent.relname,
                &before.relname,
            )?;
            let names = self.inherited_requirements(parent)?;
            w.reconcile_requirements(id, schema, &names, inheritance::Membership::Attach)?;
            self.attach_checks(parent, child)?;
            w.inherit(&parent.parent, &mut next, bound)?;
        } else {
            let link = self.detach_link(&parent.parent, before)?;
            if finalizing && link.inhdetachpending == 0 {
                return Err(Error::NoPendingDetach(before.relname.clone()));
            }
            if !finalizing && link.inhdetachpending != 0 {
                return Err(Error::DetachConflict(format!(r#"cannot detach partition "{}""#, before.relname)));
            }
            w.remove(&link)?;
            let dep = w
                .read
                .outgoing(ObjectAddress::relation(id))?
                .into_iter()
                .find(|d| {
                    d.refclassid == Class::DEF.oid
                        && d.refobjid == link.inhparent
                        && d.deptype == "a"
                })
                .ok_or(Error::InvalidCatalog)?;
            w.remove(&dep)?;
            w.remove_members(link.inhparent, &[id])?;
            w.reconcile_requirements(id, schema, &[], inheritance::Membership::Detach)?;
            self.detach_checks(id)?;
            self.detach_foreign_keys(id)?;
            self.detach_triggers(before)?;
            self.detach_indexes(id)?;
            next.relispartition = 0;
            next.relpartbound = None;
        }
        let parent_attrs = w.read.attributes(parent.parent.oid)?;
        // DETACH removes inherited identities recursively. ATTACH merges
        // attributes only on the relation being attached.
        if bound.is_none() && parent_attrs.iter().any(|a| !a.attidentity.is_empty()) {
            for descendant in child.parents.iter().map(|p| p.parent.oid)
                .chain(child.tables.iter().map(|t| t.before.oid)).filter(|oid| *oid != id)
            {
                for old in w.read.attributes(descendant)?.into_iter().filter(|a| a.attisdropped == 0) {
                    let mut attr = old.clone();
                    attr.attidentity.clear();
                    if attr != old {
                        w.change(Some(&old), Some(&attr))?;
                    }
                }
            }
        }
        for old in w
            .read
            .attributes(id)?
            .into_iter()
            .filter(|a| a.attisdropped == 0)
        {
            let mut attr = old.clone();
            inherit_identity(&parent_attrs, &mut attr, bound.is_some())?;
            attr.set_inherited(next.relispartition != 0);
            w.change(Some(&old), Some(&attr))?;
        }
        next._revision = before._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        w.change(Some(before), Some(&next))?;
        for leaf in &mut child.tables {
            leaf.advance_revision()?;
            if leaf.before.oid != id {
                let updated = Class {
                    _revision: leaf.table.revision.get().try_into()?,
                    ..leaf.before.clone()
                };
                w.change(Some(&leaf.before), Some(&updated))?;
            }
        }
        Ok(())
    }
}

fn inherit_identity(parent: &[Attribute], attr: &mut Attribute, attach: bool) -> Result<(), Error> {
    let source = parent.iter().find(|a| a.attisdropped == 0 && a.attname == attr.attname)
        .ok_or(Error::InvalidCatalog)?;
    if attach {
        super::ordinary_membership::check_child_generation(source, attr)?;
        if !attr.attidentity.is_empty()
            || (!source.attidentity.is_empty() && attr.atthasdef != 0)
        {
            return Err(Error::InvalidPartition);
        }
        attr.attidentity.clone_from(&source.attidentity);
    } else {
        attr.attidentity.clear();
    }
    Ok(())
}

impl Writer<'_> {
    pub(super) fn remove_members(self, id: Oid, removed: &[Oid]) -> Result<(), Error> {
        let class = self.read.require::<Class>(id)?;
        let next = Class {
            _revision: class._revision.checked_add(1).ok_or(Error::IdExhausted)?,
            ..class.clone()
        };
        self.change(Some(&class), Some(&next))?;
        let p = self.read.require::<Partitioned>(id)?;
        if removed.contains(&p.partdefid) {
            let new = Partitioned {
                partdefid: Oid::INVALID,
                ..p.clone()
            };
            self.change(Some(&p), Some(&new))?;
        }
        Ok(())
    }
}
