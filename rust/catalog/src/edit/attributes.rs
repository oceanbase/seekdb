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
use std::collections::BTreeSet;

#[derive(Default)]
pub struct RevisionDependencies {
    pub deletions: Vec<(ObjectAddress, DropBehavior)>,
    pub foreign_keys: BTreeSet<Oid>,
    domain_columns: BTreeSet<u64>,
    pub(super) checks: BTreeSet<Oid>,
    pub(super) indexes: BTreeSet<Oid>,
    pub(super) statistics: BTreeSet<Oid>,
}

impl RevisionDependencies {
    pub fn affects_indexes(&self, table: &Table) -> bool {
        table.indexes.iter().any(|index| self.indexes.contains(&index.oid))
    }

    pub fn has_statistics_changes(&self) -> bool {
        !self.statistics.is_empty()
    }

    pub fn has_domain_changes(&self) -> bool {
        !self.domain_columns.is_empty()
    }
}

impl CatalogEdit<'_> {
    pub fn revised_domain_checks(
        &self,
        table: &crate::Relation,
        impact: &RevisionDependencies,
    ) -> Result<Vec<crate::Check>, Error> {
        self.writer().read.domain_checks(table.codec(), |id| impact.domain_columns.contains(&id))
    }

    /// Match visible slots by attnum. Hidden storage keys may move on rewrite.
    pub fn revision_dependencies(
        &self,
        edit: ColumnTarget<'_>,
        schema: &VersionedColumns,
        cascade: &std::collections::BTreeSet<u64>,
        dropped_requirements: &BTreeSet<u64>,
        changes_value: impl Fn(u64) -> bool,
    ) -> Result<RevisionDependencies, Error> {
        let read = self.writer().read;
        let oid = edit.oid();
        let mut impact = RevisionDependencies::default();
        let mut next = schema.columns.iter().filter(|c| c.definition.visible);
        for (i, old) in edit
            .schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .enumerate()
        {
            let new = next.next().ok_or(Error::InvalidCatalog)?;
            if old.lifetime.dropped.is_some() {
                continue;
            }
            let num = i64::try_from(i + 1)?;
            if new.lifetime.dropped.is_some() {
                let mode = if cascade.contains(&old.definition.storage.id) {
                    DropBehavior::Cascade
                } else {
                    DropBehavior::Restrict
                };
                impact.deletions.push((ObjectAddress::column(oid, num)?, mode));
                continue;
            }
            if old.definition.sql_type != new.definition.sql_type
                || changes_value(old.definition.storage.id)
            {
                if new.definition.sql_type.as_ref().is_some_and(|ty| ty.is_domain()) {
                    impact.domain_columns.insert(new.definition.storage.id);
                }
                for dep in read.incoming(ObjectAddress::column(oid, num)?)? {
                    if dep.classid == Class::DEF.oid {
                        impact.indexes.insert(dep.objid);
                    } else if dep.classid == Statistics::DEF.oid {
                        // A field selection on another table's composite column
                        // also depends on this attribute, but is bound to that table.
                        if read.require::<Statistics>(dep.objid)?.stxrelid == oid {
                            impact.statistics.insert(dep.objid);
                        }
                    } else if dep.classid == Constraint::DEF.oid {
                        let row = read.require::<Constraint>(dep.objid)?;
                        match row.contype.as_str() {
                            "f" => impact.foreign_keys.insert(row.oid),
                            "c" if row.conrelid == oid => impact.checks.insert(row.oid),
                            "x" => impact.indexes.insert(row.conindid),
                            _ => false,
                        };
                    }
                }
            }
            if !old.definition.generated
                && old.definition.storage.has_current_default
                && !new.definition.storage.has_current_default
            {
                let default = read.attribute_default(oid, num)?;
                impact.deletions.push((
                    ObjectAddress::default_expr(default.oid),
                    DropBehavior::Restrict,
                ));
            }
            if !old.definition.nullable && (new.definition.nullable || (!edit.inherited() && dropped_requirements.contains(&old.definition.storage.id))) {
                for index in read.children::<IndexEntry>(Oid(2678), oid)? {
                    if new.definition.nullable && index.indisreplident != 0 && super::adopt_index::attributes(&index)?
                        .into_iter().take(index.indnkeyatts as usize).any(|key| i64::from(key) == num)
                    {
                        return Err(Error::ReplicaColumnRequired(
                            String::from_utf8_lossy(&old.definition.name).into_owned(),
                        ));
                    }
                }
                let mut required = None;
                for dep in read.incoming(ObjectAddress::column(oid, num)?)? {
                    if dep.classid == Constraint::DEF.oid
                        && read.require::<Constraint>(dep.objid)?.contype == "n"
                    {
                        required = Some(ObjectAddress::constraint(dep.objid));
                        break;
                    }
                }
                impact.deletions.push((
                    required.ok_or(Error::InvalidCatalog)?,
                    DropBehavior::Restrict,
                ));
            }
        }
        for added in next {
            if added.lifetime.contains(schema.generation)
                && added.definition.sql_type.as_ref().is_some_and(|ty| ty.is_domain())
            {
                impact.domain_columns.insert(added.definition.storage.id);
            }
        }
        Ok(impact)
    }
}

impl CatalogEdit<'_> {
    pub(super) fn lock_references(&self, refs: &query::codec::References) -> Result<(), Error> {
        let reader = self.writer().read;
        self.lock_column_types(None, refs.row_types.clone())?;
        // A function's OID and pg_proc row survive a change to its argument
        // or result layout. Pin those descriptors before the procedure, in
        // ALTER's lock order. lock_relation_path rechecks pg_class revisions
        // after waiting so a stale backfill cannot be published.
        let mut layouts = BTreeSet::new();
        for &oid in &refs.procedures {
            for dep in reader.outgoing(ObjectAddress::procedure(oid))? {
                if dep.refclassid == TypeDefinition::DEF.oid {
                    let ty = reader.require::<TypeDefinition>(dep.refobjid)?;
                    if ty.typtype == "c" {
                        layouts.insert(ty.typrelid);
                    }
                }
            }
        }
        for oid in layouts {
            let owner = reader.require::<Class>(oid)?;
            self.lock_relation_path(owner, catalog_storage::ObjectLockMode::AccessShare)?;
        }
        for &oid in &refs.operators {
            self.lock_operator(oid, catalog_storage::ObjectLockMode::AccessShare)?;
        }
        for &oid in &refs.procedures {
            self.lock_procedure(oid, catalog_storage::ObjectLockMode::AccessShare)?;
        }
        for (&oid, columns) in &refs.relations {
            if !columns.is_empty() || oid < Oid(crate::FIRST) {
                continue;
            }
            let class = reader.require::<Class>(oid)?;
            let ns = reader.require::<Namespace>(class.relnamespace)?;
            let locked = self.lock_class(
                TableName {
                    schema: &ns.nspname,
                    table: &class.relname,
                },
                &class.relkind,
                catalog_storage::ObjectLockMode::AccessShare,
            )?;
            if locked.oid != oid {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(())
    }

    pub(super) fn alter_attributes(
        &self,
        class: &Class,
        schema: &VersionedColumns,
        names: &[NotNullName],
        inherited: bool,
    ) -> Result<(), Error> {
        if class.relispartition == 0 || inherited {
            return self.attributes(class, schema, names);
        }
        // An independent partition ALTER may change local NOT NULL
        // constraints but must preserve the parent's inherited layout.
        let previous = self.writer().read.attributes(class.oid)?;
        let columns = schema.columns.iter().filter(|c| c.definition.visible);
        if previous.len() != columns.clone().count() {
            return Err(Error::UnsupportedConstraint);
        }
        for (index, (old, column)) in previous.iter().zip(columns).enumerate() {
            let mut next = Attribute::table_column(class, index + 1, column, Some(old))?;
            next.attnotnull = old.attnotnull;
            // Storage organization is local to the leaf. ATTACH may promote
            // columns that already match the inherited logical declaration.
            if next._key_position != old._key_position {
                next._key_position = old._key_position;
                next._added = old._added;
            }
            // A new generation expression is bound after this layout is
            // staged. Its pg_attrdef row is temporarily absent.
            if !old.attgenerated.is_empty() && next.atthasdef == 0 {
                next.attgenerated.clone_from(&old.attgenerated);
                next.atthasdef = old.atthasdef;
            }
            if &next != old {
                return Err(Error::UnsupportedConstraint);
            }
        }
        // No new requirement is inherited from the parent in this command.
        self.write_attributes(class, schema, names, Some(&[]))
    }

    pub(super) fn attributes(
        &self,
        class: &Class,
        schema: &VersionedColumns,
        names: &[NotNullName],
    ) -> Result<(), Error> {
        self.write_attributes(class, schema, names, None)
    }

    // During CREATE PARTITION a column can be required both locally
    // and by the parent. A local declaration owns the constraint name.
    pub(super) fn write_attributes(
        &self,
        class: &Class,
        schema: &VersionedColumns,
        names: &[NotNullName],
        parent_names: Option<&[NotNullName]>,
    ) -> Result<(), Error> {
        let writer = self.writer();
        let resolver = self.catalog.resolver(self.snapshot);
        if matches!(class.relkind.as_str(), "r" | "p" | "m" | "f") {
            if schema.columns.iter().any(|c| c.definition.visible
                && c.lifetime.contains(schema.generation)
                && c.definition.name == crate::ROWID_NAME.as_bytes())
            {
                return Err(Error::ColumnNameCollision(class.relname.clone(), crate::ROWID_NAME.into()));
            }
            let attr = Attribute::rowid(class.oid);
            let previous = if class._revision == 1 { None } else { writer.read.get::<Attribute>(attr._key)? };
            match (previous, class.stores_rowid(schema)) {
                (None, true) => writer.insert(&attr)?,
                (Some(old), false) => {
                    writer.read.check_rowid_dependencies(class.oid)?;
                    writer.remove_column_acl(&old)?;
                    writer.remove(&old)?;
                }
                _ => {}
            }
        }
        let previous = if class._revision == 1 {
            for attr in class.system_attributes() {
                writer.insert(&attr)?;
            }
            Vec::new()
        } else {
            writer.read.attributes(class.oid)?
        };
        // Deletions are already visible here. A replacement may leave
        // attnotnull unchanged even though its old pg_constraint row is gone.
        let retained: BTreeSet<_> = if previous.iter().any(|a| a.attnotnull != 0) {
            writer.read.children::<Constraint>(Oid(2665), class.oid)?.into_iter()
                .filter(|c| c.contype == "n").map(|c| c.conkey).collect()
        } else {
            BTreeSet::new()
        };
        for (i, column) in schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .enumerate()
        {
            let old = previous.get(i);
            let a = Attribute::table_column(class, i + 1, column, old)?;
            if old.is_some_and(|prev| prev.attisdropped == 0 && (a.attisdropped != 0
                || (prev.atttypid, prev.atttypmod, prev.attcollation)
                    != (a.atttypid, a.atttypmod, a.attcollation))) {
                if let Some(stats) = writer.read.get::<Statistic>(a._key)? {
                    writer.remove(&stats)?;
                }
            }
            if a.attisdropped == 0
                && old.is_some_and(|prev| {
                    (prev.atttypid, prev.atttypmod, prev.attcollation)
                        != (a.atttypid, a.atttypmod, a.attcollation)
                })
            {
                let dependencies = writer.read.incoming(ObjectAddress::column(class.oid, a.attnum)?)?;
                if let Some(dep) = dependencies.iter().find(|dep| dep.classid == Rewrite::DEF.oid) {
                    let rule = self.resolver().describe_object(dep.classid, dep.objid, 0)?.ok_or(Error::InvalidCatalog)?;
                    return Err(Error::ColumnUsedByView(rule, a.attname));
                }
                for dep in dependencies
                    .iter()
                    .filter(|dep| dep.classid == Proc::DEF.oid)
                {
                    if writer.read.require::<Proc>(dep.objid)?.prosqlbody.is_none() {
                        continue;
                    }
                    let routine = self
                        .resolver()
                        .describe_object(dep.classid, dep.objid, 0)?
                        .ok_or(Error::InvalidCatalog)?;
                    return Err(Error::ColumnUsedByRoutine(routine, a.attname));
                }
            }
            if a.attisdropped == 0 && old.is_none_or(|old| old.atttypid != a.atttypid) {
                if let Some(builtin) = sql_types::postgres::Oid::as_builtin(a.atttypid) {
                    if resolver.builtin_type(builtin.name())? != Some(builtin) {
                        return Err(Error::InvalidCatalog);
                    }
                } else {
                    writer.record_dependency(
                        ObjectAddress::column(class.oid, a.attnum)?,
                        ObjectAddress::row_type(a.atttypid),
                        DependencyKind::Normal,
                    )?;
                }
            }
            if old.is_some_and(|prev| {
                prev.atttypid != a.atttypid
                    && prev.attisdropped == 0
                    && a.attisdropped == 0
                    && sql_types::postgres::Oid::as_builtin(prev.atttypid).is_none()
            }) {
                return Err(Error::UnsupportedConstraint);
            }
            if let Some(old) = old.filter(|_| a.attisdropped != 0) {
                writer.remove_column_acl(old)?;
            }
            if old != Some(&a) {
                writer.change(old, Some(&a))?;
            }
            if a.attisdropped != 0 {
                continue;
            }
            let was_required = old.is_some_and(|o| o.attisdropped == 0 && o.attnotnull != 0
                && retained.contains(&format!("{{{}}}", o.attnum)));
            let required = a.attnotnull != 0 && a.attisdropped == 0;
            if required && !was_required {
                let local = names.iter().find(|n| n.column == a.attname.as_bytes());
                let parent = parent_names.and_then(|names| names.iter().find(|n| n.column == a.attname.as_bytes()));
                let inherited = parent_names.map_or(class.relispartition != 0, |_| parent.is_some());
                let no_inherit = local.is_some_and(|n| n.no_inherit);
                if no_inherit && class.relkind == "p" {
                    return Err(Error::PartitionNotNull);
                }
                let explicit = local.or(parent).filter(|n| !n.constraint.is_empty());
                let conname = match explicit {
                    Some(n) => {
                        writer.object_name(class, &n.constraint, false, NameScope::Constraint)?
                    }
                    None => writer.available_name(
                        class.relnamespace,
                        class.oid,
                        &format!("{}_{}_not_null", class.relname, a.attname),
                        true,
                        NameScope::Constraint,
                        Some(&self.reserved_constraints),
                    )?,
                };
                let oid = writer.oid()?;
                writer.insert(&Constraint {
                    conislocal: (!inherited || (parent_names.is_some() && local.is_some())).into(),
                    coninhcount: inherited.into(),
                    // CREATE starts with no historical rows, even if LIKE or
                    // an ancestor supplied an unvalidated constraint.
                    convalidated: (class._revision == 1 || local.or(parent).is_none_or(|n| n.validated)).into(),
                    conbin: None,
                    oid,
                    conname,
                    connamespace: class.relnamespace,
                    contype: "n".into(),
                    conrelid: class.oid,
                    condeferrable: 0, condeferred: 0, conperiod: 0, conenforced: 1,
                    conparentid: Oid::INVALID, confrelid: Oid::INVALID,
                confkey: None, confupdtype: String::new(), confdeltype: String::new(), confdelsetcols: None, confmatchtype: String::new(),
                    contypid: Oid::INVALID, conexclop: None, conkey: format!("{{{}}}", a.attnum), connoinherit: no_inherit.into(),
                conindid: Oid::INVALID,
                })?;
                writer.record_dependency(
                    ObjectAddress::constraint(oid),
                    ObjectAddress::column(class.oid, a.attnum)?,
                    DependencyKind::Auto,
                )?;
            }
            if required && was_required {
                if let Some(name) = names.iter().find(|n| n.column == a.attname.as_bytes() && !n.constraint.is_empty()) {
                    if let Some(row) = writer.read.children::<Constraint>(Oid(2665), class.oid)?
                        .into_iter().find(|c| c.contype == "n" && c.conname == name.constraint)
                    {
                        let mut next = row.clone();
                        next.connoinherit = name.no_inherit.into();
                        if next != row {
                            writer.change(Some(&row), Some(&next))?;
                        }
                    }
                }
            }
            self.write_default(&a, old, &column.definition)?;
        }
        Ok(())
    }

    pub(super) fn write_default(
        &self,
        a: &Attribute,
        old: Option<&Attribute>,
        definition: &catalog_types::column_history::ColumnDefinition,
    ) -> Result<(), Error> {
        if a.atthasdef == 0 && !old.is_some_and(|o| !o.attgenerated.is_empty()) {
            return Ok(());
        }
        let writer = self.writer();
        let resolver = self.catalog.resolver(self.snapshot);
        // Only an ALTER of the owning column may discard its internal
        // generation expression. A regular DROP follows dependency edges.
        let removed = old.is_some_and(|o| !o.attgenerated.is_empty() && a.attgenerated.is_empty());
        if removed {
            let owner = writer.read.attribute_default(a.attrelid, a.attnum)?;
            writer.remove_object(ObjectAddress::default_expr(owner.oid))?;
        }
        let default = if !removed && a.atthasdef != 0 && old.is_some_and(|a| a.atthasdef != 0) {
            Some(writer.read.attribute_default(a.attrelid, a.attnum)?)
        } else {
            None
        };
        if a.atthasdef != 0 {
            let new = DefaultExpr {
                oid: match &default {
                    Some(d) => d.oid,
                    None => writer.oid()?,
                },
                adrelid: a.attrelid,
                adnum: a.attnum,
                adbin: String::from_utf8(definition.storage.current_default.clone())
                    .map_err(|_| Error::InvalidCatalog)?,
            };
            if default.as_ref() != Some(&new) {
                let address = ObjectAddress::default_expr(new.oid);
                if a.attgenerated.is_empty() {
                    let refs = new.dependencies(resolver)?;
                    self.lock_references(&refs)?;
                    if default.is_some() {
                        for dep in writer.read.outgoing(address)? {
                            if dep.deptype == "n" {
                                writer.remove(&dep)?;
                            }
                        }
                    }
                    for edge in crate::DependencyEdge::references(address, &refs, None)? {
                        writer.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
                    }
                }
                writer.change(default.as_ref(), Some(&new))?;
                if default.is_none() {
                    writer.record_dependency(
                        ObjectAddress::default_expr(new.oid),
                        ObjectAddress::column(a.attrelid, a.attnum)?,
                        DependencyKind::Auto,
                    )?;
                }
            }
        }
        Ok(())
    }
}

impl DefaultExpr {
    pub(crate) fn dependencies(
        &self,
        resolver: crate::Resolver<'_, '_>,
    ) -> Result<query::codec::References, Error> {
        query::codec::decode_default_definition(self.adbin.as_bytes(), &resolver)
            .map(|(_, refs)| refs)
            .map_err(|_| Error::InvalidCatalog)
    }
}

impl Reader<'_> {
    // A stored projection on a parent also needs its physical locator in
    // every descendant. Refuse changes that would invalidate that view.
    pub(super) fn check_rowid_dependencies(self, oid: Oid) -> Result<(), Error> {
        let mut pending = vec![oid];
        let mut seen = BTreeSet::new();
        while let Some(owner) = pending.pop() {
            if !seen.insert(owner) { continue; }
            let rowid = ObjectAddress::column(owner, i64::from(crate::ROWID_ATTRIBUTE))?;
            if !self.incoming(rowid)?.is_empty() {
                return Err(Error::DependentObjects);
            }
            for link in self.inheritance_links(owner)? {
                pending.push(link.inhparent);
            }
        }
        Ok(())
    }
}
