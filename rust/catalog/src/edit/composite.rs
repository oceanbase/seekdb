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
mod layout;
use std::collections::{BTreeMap, BTreeSet};

pub use layout::RecordIndexes;

pub struct RecordChange {
    pub indexes: RecordIndexes,
    pub width: usize,
    pub projection: Vec<Option<usize>>,
    pub tables: Vec<(TableEdit, crate::Relation, values::record::RecordPaths)>,
}

impl CatalogEdit<'_> {
    /// Lock each referenced type before inspecting its attributes. An ALTER
    /// cannot introduce a path back to its own row type, even through a
    /// composite that already contains another composite.
    pub(super) fn validate_and_lock_columns(
        &self,
        target: Option<&Class>,
        schema: &VersionedColumns,
    ) -> Result<(), Error> {
        // Dropped attributes keep their numbers. The internal row locator
        // has no pg_attribute entry and consumes no SQL column slot.
        const MAX_HEAP_ATTRIBUTES: usize = 1600;
        if schema.columns.len() > MAX_HEAP_ATTRIBUTES
            && schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .count()
                > MAX_HEAP_ATTRIBUTES
        {
            return Err(Error::TooManyColumns(MAX_HEAP_ATTRIBUTES));
        }
        let pending = schema
            .columns
            .iter()
            .filter(|col| col.lifetime.contains(schema.generation))
            .filter_map(|col| col.definition.sql_type.clone())
            .filter(|ty| ty.oid() >= Oid(FIRST))
            .map(|ty| ty.oid())
            .collect();
        self.lock_column_types(target, pending)
    }

    pub fn check_attribute_type(&self, target: ColumnTarget<'_>, oid: Oid) -> Result<(), Error> {
        self.lock_column_types(Some(target.class), BTreeSet::from([oid]))
    }

    pub(super) fn require_type_usage(&self, ty: &TypeDefinition) -> Result<(), Error> {
        // The array and element share the element's privileges.
        let element;
        let acl = if ty.typelem == Oid::INVALID {
            ty
        } else {
            element = self.bound_type(ty.typelem)?;
            &element
        };
        let reader = self.writer().read;
        let range;
        let label_oid = acl.oid;
        let acl = if acl.typtype == "m" {
            let owner = reader.resolver().multirange_owner(acl.oid)?.ok_or(Error::InvalidCatalog)?;
            range = self.bound_type(owner)?;
            &range
        } else {
            acl
        };
        if acl.typacl.is_some()
            && !reader.has_acl(acl, self.actor, sql_types::postgres::acl::Privileges::USAGE, Default::default())?
        {
            let label = reader.resolver().with_search_path(self.path).format_type(label_oid, None)?;
            return Err(Error::RelationPermission("type", label));
        }
        Ok(())
    }

    pub(super) fn lock_column_types(
        &self,
        target: Option<&Class>,
        mut pending: BTreeSet<Oid>,
    ) -> Result<(), Error> {
        let reader = self.writer().read;
        // USAGE is checked on the declared types, not all their domain
        // ancestors. Still lock those ancestors and check for recursion.
        let declared = pending.clone();
        let mut visited = BTreeSet::new();
        while let Some(oid) = pending.pop_first() {
            if oid < Oid(FIRST) || !visited.insert(oid) {
                continue;
            }
            if let Some(class) = target.filter(|class| class.reltype == oid) {
                return Err(Error::RecursiveType(class.relname.clone()));
            }
            let ty = self.bound_type(oid)?;
            if declared.contains(&oid) {
                self.require_type_usage(&ty)?;
            }
            if ty.is_declared_scalar() || ty.typtype == "m" {
                self.lock_scalar_type(&ty, catalog_storage::ObjectLockMode::AccessShare)?;
                if ty.typbasetype != Oid::INVALID {
                    pending.insert(ty.typbasetype);
                }
                // A composite must not contain itself through a range or its companion.
                if ty.typtype == "m" {
                    pending.insert(reader.resolver().multirange_owner(oid)?.ok_or(Error::InvalidCatalog)?);
                } else if ty.typtype == "r" && target.is_some() {
                    pending.insert(reader.require::<RangeDefinition>(oid)?.rngsubtype);
                }
                continue;
            }
            if ty.typelem != Oid::INVALID {
                // The array is internally owned by the element type. Its
                // lifetime is protected by the element's lock.
                pending.insert(ty.typelem);
                continue;
            }
            let owner = reader.require::<Class>(ty.typrelid)?;
            if ty.typtype != "c" || owner.reltype != oid || owner.oid < Oid(FIRST) {
                return Err(Error::WrongObjectType);
            }
            // Referencing a type requires USAGE (checked above). The class
            // protects its descriptor, and need not belong to the caller.
            let owner = self.lock_relation_path(owner, catalog_storage::ObjectLockMode::AccessShare)?;
            // A freshly allocated type cannot already be referenced.
            if target.is_some() {
                pending.extend(
                    reader
                        .attributes(owner.oid)?
                        .into_iter()
                        .filter(|a| a.attisdropped == 0 && a.atttypid >= Oid(FIRST))
                        .map(|a| a.atttypid),
                );
            }
        }
        Ok(())
    }

    pub fn lock_composite_schema(
        &self, name: TableName<'_>,
    ) -> Result<(Oid, VersionedColumns), Error> {
        let old = self.lock_class(name, "c", catalog_storage::ObjectLockMode::AccessExclusive)?;
        let mut schema = self.writer().read.column_schema(&old)?;
        schema.generation = schema.generation.checked_add(1).ok_or(Error::IdExhausted)?;
        Ok((old.oid, schema))
    }

    pub fn revise_composite(
        &self, oid: Oid, schema: VersionedColumns, retyped: &BTreeSet<u64>,
    ) -> Result<Option<RecordChange>, Error> {
        let w = self.writer();
        let old = w.read.require::<Class>(oid)?;
        self.validate_and_lock_columns(Some(&old), &schema)?;
        let plan = self.record_change(&old, &schema, |_| false, retyped)?;
        let mut class = old.clone();
        class._generation = schema.generation.into();
        class._revision = class._revision.checked_add(1).ok_or(Error::IdExhausted)?;
        class.relnatts = schema
            .columns
            .len()
            .try_into()
            .map_err(|_| Error::IdExhausted)?;
        w.change(Some(&old), Some(&class))?;
        self.attributes(&class, &schema, &[])?;
        Ok(plan)
    }

    pub fn table_record_change(
        &self,
        edit: ColumnTarget<'_>,
        schema: &VersionedColumns,
        generated: impl Fn(&[u8]) -> bool,
    ) -> Result<Option<RecordChange>, Error> {
        self.record_change(edit.class, schema, generated, &BTreeSet::new())
    }

    fn record_change(
        &self,
        class: &Class,
        schema: &VersionedColumns,
        generated: impl Fn(&[u8]) -> bool,
        requested: &BTreeSet<u64>,
    ) -> Result<Option<RecordChange>, Error> {
        let r = self.writer().read;
        let deps = r.record_dependents(class.reltype)?;
        if deps.is_empty() {
            return Ok(None);
        }
        let attrs = r.attributes(class.oid)?;
        let mut projection = Vec::new();
        let mut requires_value = false;
        let mut retyped = BTreeSet::new();
        let mut width = 0;
        for (i, c) in schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .enumerate()
        {
            let old = attrs.get(i).filter(|a| a.attisdropped == 0);
            if c.lifetime.contains(schema.generation) {
                if let Some(a) = old {
                    if requested.contains(&c.definition.storage.id)
                        || !c.definition.sql_type.as_ref().is_some_and(|ty| {
                            ty.oid() == a.atttypid && i64::from(ty.typmod()) == a.atttypmod
                        })
                    {
                        retyped.insert(a.attnum);
                    }
                    // Existing composite values retain stored fields. Replacing their
                    // generation expression requires more than an identity projection.
                    if !a.attgenerated.is_empty() && generated(&c.definition.name) {
                        for dep in r.incoming(ObjectAddress::column(class.oid, a.attnum)?)? {
                            if dep.classid == Class::DEF.oid && dep.objsubid == 0 && dep.objid != class.oid {
                                let owner = r.require::<Class>(dep.objid)?;
                                if owner.relkind == "p" {
                                    return Err(Error::UnexpectedColumnDependent(owner.relname));
                                }
                            }
                        }
                        requires_value |= a.attgenerated == "s";
                    }
                    projection.push(Some(width));
                } else {
                    requires_value |= generated(&c.definition.name)
                        || c.definition.generated
                        || c.definition.storage.has_current_default
                        || c.definition.storage.has_original_default;
                    projection.push(None)
                }
            }
            width += usize::from(old.is_some());
        }
        let indexes = if retyped.is_empty() {
            RecordIndexes::default()
        } else {
            self.validate_record_layout(class, schema, deps, &retyped)?
        };
        if !requires_value && projection.iter().copied().eq((0..width).map(Some)) {
            return Ok((!indexes.is_empty()).then_some(RecordChange {
                indexes, width, projection, tables: Vec::new(),
            }));
        }
        let fields = schema.columns.iter()
            .filter(|c| c.definition.visible && c.lifetime.contains(schema.generation))
            .map(|c| c.definition.sql_type.clone().ok_or(Error::InvalidCatalog))
            .collect::<Result<Vec<_>, _>>()?;
        let mut change = self.plan_records(class, width, projection, requires_value, &fields)?;
        change.indexes = indexes;
        Ok(Some(change))
    }

    pub(super) fn plan_records(
        &self,
        class: &Class,
        width: usize,
        projection: Vec<Option<usize>>,
        requires_value: bool,
        fields: &[sql_types::SqlType],
    ) -> Result<RecordChange, Error> {
        let r = self.writer().read;
        let mut owners = BTreeMap::<Oid, values::record::RecordPaths>::new();
        use values::record::Step;
        let mut pending = vec![(class.reltype, Vec::<Step>::new())];
        let mut visited = BTreeSet::new();
        while let Some((ty, path)) = pending.pop() {
            if !visited.insert((ty, path.clone())) {
                continue;
            }
            if path.len() > 64 {
                return Err(Error::DependentObjects);
            }
            for dep in r.record_dependents(ty)? {
                // Local checks and expression indexes are rebound and
                // validated by this table's own ALTER plan.
                if dep.classid == Constraint::DEF.oid && r.require::<Constraint>(dep.objid)?.conrelid == class.oid {
                    continue;
                }
                if dep.classid == Class::DEF.oid && dep.objsubid == 0
                    && r.get::<IndexEntry>(dep.objid)?.is_some_and(|i| i.indrelid == class.oid) {
                    continue;
                }
                if class.relkind == "p"
                    && dep.classid == Class::DEF.oid
                    && dep.objid == class.oid
                    && dep.objsubid == 0
                {
                    continue;
                }
                // The cast names types and a procedure, but stores no record value.
                if dep.classid == Cast::DEF.oid {
                    continue;
                }
                if dep.classid == Proc::DEF.oid {
                    let proc = r.require::<Proc>(dep.objid)?;
                    let append_only = !requires_value
                        && projection
                            .iter()
                            .take(width)
                            .copied()
                            .eq((0..width).map(Some));
                    let type_id = ty.0.to_string();
                    let argument = proc
                        .proargtypes
                        .split_ascii_whitespace()
                        .any(|arg| arg == type_id);
                    if proc.prorettype == ty || append_only && argument {
                        continue;
                    }
                }
                if dep.classid == Statistics::DEF.oid {
                    if requires_value {
                        let stats = r.require::<Statistics>(dep.objid)?;
                        return Err(record_in_use(class, format!("statistics object {}", stats.stxname)));
                    }
                    continue;
                }
                if dep.classid == Rewrite::DEF.oid {
                    if requires_value {
                        let rule = r.require::<Rewrite>(dep.objid)?;
                        return Err(record_in_use(class, rule.description(r)?));
                    }
                    continue;
                }
                if dep.classid != Class::DEF.oid || dep.objsubid == 0 || dep.objid == class.oid {
                    return Err(Error::DependentObjects);
                }
                let owner = r.require::<Class>(dep.objid)?;
                let (slot, attr) = r
                    .attributes(owner.oid)?
                    .into_iter()
                    .filter(|a| a.attisdropped == 0)
                    .enumerate()
                    .find(|(_, a)| a.attnum == i64::from(dep.objsubid))
                    .ok_or(Error::InvalidCatalog)?;
                let layout = attr.type_ref(r)?;
                let mut subpath = path.clone();
                if layout.base_type().record_element() == Some(ty) {
                    subpath.insert(0, Step::EachElement);
                } else if layout.base_type().oid() != ty {
                    return Err(Error::InvalidCatalog);
                }
                match owner.relkind.as_str() {
                    "r" => {
                        if requires_value {
                            return Err(record_in_use(
                                class,
                                format!("column \"{}.{}\"", owner.relname, attr.attname),
                            ));
                        }
                        owners
                            .entry(owner.oid)
                            .or_default()
                            .entry(attr.atttypid)
                            .or_default()
                            .insert(subpath.clone());
                    }
                    "c" => {
                        let ns = r.require::<Namespace>(owner.relnamespace)?;
                        self.lock_class(
                            TableName {
                                schema: &ns.nspname,
                                table: &owner.relname,
                            },
                            "c",
                            catalog_storage::ObjectLockMode::AccessExclusive,
                        )?;
                    }
                    _ => return Err(Error::DependentObjects),
                }
                let mut next = vec![Step::Field(slot)];
                next.extend(subpath);
                pending.push((owner.reltype, next));
            }
        }
        let mut tables = Vec::new();
        for (oid, paths) in owners {
            let owner = r.require::<Class>(oid)?;
            if owner.relkind != "r" {
                return Err(Error::DependentObjects);
            }
            let ns = r.require::<Namespace>(owner.relnamespace)?;
            let mut table = self.table(TableName {
                schema: &ns.nspname,
                table: &owner.relname,
            })?;
            if table.table.oid != oid {
                return Err(Error::InvalidCatalog);
            }
            // Decode with the locked source layout. The new composite
            // declaration is not yet visible through this catalog snapshot.
            let source = table.table.clone().into_descriptor()?;
            for (record, layout) in &mut table.table.record_types {
                if *record == class.reltype {
                    fields.clone_into(layout);
                }
            }
            tables.push((table, source, paths));
        }
        Ok(RecordChange {
            indexes: RecordIndexes::default(),
            width,
            projection,
            tables,
        })
    }
}

fn record_in_use(class: &Class, object: String) -> Error {
    if class.relkind == "c" {
        Error::CompositeTypeInUse(class.relname.clone(), object)
    } else {
        Error::RowTypeInUse(class.relname.clone(), object)
    }
}

impl Reader<'_> {
    // Resolve the dependent object from the same catalog snapshot used
    // for the layout check. A whole relation may own a partition expression.
    fn record_user(self, dep: &Dependency) -> Result<Option<String>, Error> {
        let attribute = |table: Oid, number: i64| {
            self.require::<Attribute>((i64::from(table) << 16) | number)
        };
        Ok(Some(match dep.classid {
            id if id == Statistics::DEF.oid => format!("statistics object {}", self.require::<Statistics>(dep.objid)?.stxname),
            id if id == Rewrite::DEF.oid => {
                let rule = self.require::<Rewrite>(dep.objid)?;
                rule.description(self)?
            }
            id if id == Constraint::DEF.oid => {
                let key = self.require::<Constraint>(dep.objid)?;
                if key.contypid != Oid::INVALID {
                    return Ok(Some(format!("constraint {}", key.conname)));
                }
                let table = self.require::<Class>(key.conrelid)?;
                format!("constraint {} on table {}", key.conname, table.relname)
            }
            id if id == DefaultExpr::DEF.oid => {
                let default = self.require::<DefaultExpr>(dep.objid)?;
                let table = self.require::<Class>(default.adrelid)?;
                let attr = attribute(table.oid, default.adnum)?;
                let kind = if attr.attgenerated.is_empty() { "default value" } else { "generation expression" };
                format!("{kind} for column {} of table {}", attr.attname, table.relname)
            }
            id if id == TypeDefinition::DEF.oid => {
                format!("type {}", self.require::<TypeDefinition>(dep.objid)?.typname)
            }
            id if id == Class::DEF.oid => {
                let owner = self.require::<Class>(dep.objid)?;
                if dep.objsubid > 0 {
                    let attr = attribute(owner.oid, dep.objsubid)?;
                    format!(r#"column "{}.{}""#, owner.relname, attr.attname)
                } else if matches!(owner.relkind.as_str(), "i" | "I") {
                    // A key storing a record blocks changes to its layout
                    // directly. Predicates and scalar results name the index.
                    let field = if dep.refclassid == TypeDefinition::DEF.oid {
                        self.attributes(owner.oid)?.into_iter().find(|a| a.atttypid == dep.refobjid)
                    } else {
                        None
                    };
                    if let Some(field) = field {
                        format!(r#"column "{}.{}""#, owner.relname, field.attname)
                    } else {
                        format!("index {}", owner.relname)
                    }
                } else {
                    format!("table {}", owner.relname)
                }
            }
            _ => return Ok(None),
        }))
    }

    fn add_domain_dependents(self, oid: Oid, records: &mut Vec<Dependency>) -> Result<(), Error> {
        for dep in self.domain_users(oid)? {
            if dep.classid == TypeDefinition::DEF.oid && dep.deptype == "i" {
                records.extend(self.incoming(ObjectAddress::row_type(dep.objid))?);
            } else {
                records.push(dep);
            }
        }
        Ok(())
    }

    pub(super) fn record_dependents(self, ty: Oid) -> Result<Vec<Dependency>, Error> {
        let mut records = Vec::new();
        for dep in self.incoming(ObjectAddress::row_type(ty))? {
            // A typed table has its own row type and follows ALTER TABLE.
            // Include users of a companion array without treating the
            // internally generated pg_type row as a stored datum.
            if dep.classid == TypeDefinition::DEF.oid {
                if dep.deptype == "i" {
                    for user in self.incoming(ObjectAddress::row_type(dep.objid))? {
                        if user.classid == TypeDefinition::DEF.oid {
                            let domain = self.require::<TypeDefinition>(user.objid)?;
                            if domain.typtype == "d" && domain.typbasetype == dep.objid {
                                self.add_domain_dependents(domain.oid, &mut records)?;
                                continue;
                            }
                        }
                        records.push(user);
                    }
                    continue;
                }
                let domain = self.require::<TypeDefinition>(dep.objid)?;
                if domain.typtype == "d" && domain.typbasetype == ty {
                    // The domain itself follows its base OID. Walk through
                    // it to concrete columns, and retain the domain only
                    // when its analyzed default pins this descriptor.
                    self.add_domain_dependents(domain.oid, &mut records)?;
                    let Some(node) = domain.typdefaultbin else { continue };
                    let (_, refs) = query::codec::decode_default_definition(node.as_bytes(), &self.resolver())
                        .map_err(|_| Error::InvalidCatalog)?;
                    if !refs.row_types.contains(&ty) {
                        continue;
                    }
                }
            }
            if dep.classid == Class::DEF.oid && dep.objsubid == 0 {
                // Neither the type's descriptor nor a typed table stores
                // a value of this type. ALTER propagates to typed tables.
                if dep.deptype == "i" || self.require::<Class>(dep.objid)?.reloftype == ty {
                    continue;
                }
            }
            records.push(dep);
        }
        Ok(records)
    }
}
