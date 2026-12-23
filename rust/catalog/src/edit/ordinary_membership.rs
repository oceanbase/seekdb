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

//! INHERIT changes ownership of existing definitions. It never creates a
//! missing column or CHECK, moves rows, or copies indexes from the parent.
use super::*;
use crate::partition::AttributeMap;
use catalog_storage::ObjectLockMode::{AccessExclusive, ShareUpdateExclusive};

impl CatalogEdit<'_> {
    pub fn alter_inheritance(
        &self,
        name: TableName<'_>,
        expected: RelationVersion,
        source: TableName<'_>,
        detach: bool,
    ) -> Result<(), Error> {
        let child = self.lock_alteration_root(name, expected, AccessExclusive)?;
        if child.reloftype != Oid::INVALID {
            return Err(Error::TypedTable("typed tables cannot inherit".into()));
        }
        if child.relkind == "p" {
            return Err(Error::UnsupportedAlter {
                action: if detach { "NO INHERIT" } else { "INHERIT" },
                relation: child.relname,
                kind: "partitioned tables",
            });
        }
        if child.relispartition != 0 {
            return Err(Error::PartitionMembership("cannot change inheritance of a partition".into()));
        }
        let parent = self.lock_definition(source, &["r", "p"], ShareUpdateExclusive)?;
        if parent.relkind == "p" {
            return Err(Error::PartitionMembership(format!(
                r#"cannot inherit from partitioned table "{}""#, parent.relname,
            )));
        }
        if parent.relispartition != 0 {
            return Err(Error::PartitionMembership("cannot inherit from a partition".into()));
        }
        if parent.oid < Oid(crate::FIRST) {
            return Err(Error::WrongObjectType);
        }
        let writer = self.writer();
        let links = writer.read.inheritance_links(child.oid)?;
        let existing = links.iter().find(|link| link.inhparent == parent.oid);
        if detach {
            let link = existing
                .ok_or_else(|| Error::NotParent(parent.relname.clone(), child.relname.clone()))?;
            writer.change_inherited_members(&child, &parent, true)?;
            writer.remove(link)?;
            let dep = writer
                .read
                .outgoing(ObjectAddress::relation(child.oid))?
                .into_iter()
                .find(|d| {
                    d.refclassid == Class::DEF.oid && d.refobjid == parent.oid && d.deptype == "n"
                })
                .ok_or(Error::InvalidCatalog)?;
            writer.remove(&dep)?;
        } else {
            if existing.is_some() {
                return Err(Error::RepeatedParent(parent.relname));
            }
            self.check_child_triggers(&child, false)?;
            if parent.relpersistence == "t" && child.relpersistence != "t" {
                return Err(Error::InvalidColumnDefinition);
            }
            if self
                .lock_hierarchy(child.clone(), ShareUpdateExclusive)?
                .iter()
                .any(|c| c.oid == parent.oid)
            {
                return Err(Error::InheritanceCycle {
                    child: child.relname,
                    parent: parent.relname,
                });
            }
            // Existing sequence numbers are stable across NO INHERIT.
            let position = links.last().map_or(1, |link| link.inhseqno + 1);
            writer.change_inherited_members(&child, &parent, false)?;
            writer.link_ordinary_parent(&child, &parent, position.try_into()?)?;
        }
        writer.invalidate_relation(parent.oid)?;
        writer.invalidate_relation(child.oid)
    }
}

impl Writer<'_> {
    pub(super) fn link_ordinary_parent(
        self,
        child: &Class,
        parent: &Class,
        position: u16,
    ) -> Result<(), Error> {
        if !self.read.family_has_rowid(child)? {
            self.read.check_rowid_dependencies(parent.oid)?;
        }
        self.insert(&Inheritance::link(child.oid, parent.oid, position))?;
        self.record_dependency(
            ObjectAddress::relation(child.oid),
            ObjectAddress::relation(parent.oid),
            DependencyKind::Normal,
        )?;
        if parent.relhassubclass == 0 {
            let mut next = parent.clone();
            next.relhassubclass = 1;
            self.change(Some(parent), Some(&next))?;
        }
        Ok(())
    }

    fn change_inherited_members(
        self,
        child: &Class,
        parent: &Class,
        detach: bool,
    ) -> Result<(), Error> {
        let attrs = self.read.attributes(child.oid)?;
        let mut columns = Vec::new();
        for src in self
            .read
            .attributes(parent.oid)?
            .into_iter()
            .filter(|a| a.attisdropped == 0)
        {
            let name = &src.attname;
            let old = attrs
                .iter()
                .find(|a| a.attisdropped == 0 && a.attname == *name)
                .ok_or_else(|| {
                    Error::InheritanceMismatch(format!(r#"child table is missing column "{name}""#))
                })?;
            if old.atttypid != src.atttypid
                || old.atttypmod != src.atttypmod
                || old.attcollation != src.attcollation
            {
                return Err(Error::InheritanceMismatch(format!(
                    r#"child table "{}" has different type for column "{name}""#,
                    child.relname
                )));
            }
            if !detach {
                check_child_generation(&src, old)?;
            }
            let mut next = old.clone();
            adjust(&mut next.attinhcount, &mut next.attislocal, detach)?;
            columns.push((old, next));
        }
        let constraints = self.read.children::<Constraint>(Oid(2665), child.oid)?;
        for src in self.read.children::<Constraint>(Oid(2665), parent.oid)? {
            if src.connoinherit != 0 {
                continue;
            }
            let old = match src.contype.as_str() {
                "c" => constraints
                    .iter()
                    .find(|c| c.contype == "c" && c.conname == src.conname),
                "n" => {
                    let name = self.read.required_column(&src)?.attname;
                    let mut found = None;
                    for c in constraints.iter().filter(|c| c.contype == "n") {
                        if self.read.required_column(c)?.attname == name {
                            found = Some(c);
                            break;
                        }
                    }
                    if found.is_none() {
                        return Err(Error::InheritanceMismatch(format!(
                            r#"column "{name}" in child table "{}" must be marked NOT NULL"#, child.relname
                        )));
                    }
                    found
                }
                _ => continue,
            }
            .ok_or_else(|| {
                Error::InheritanceMismatch(format!(
                    r#"child table is missing constraint "{}""#,
                    src.conname
                ))
            })?;
            if !detach {
                inheritance::check_membership(&child.relname, old, src.convalidated != 0)?;
            }
            if !detach && old.conenforced < src.conenforced {
                return Err(Error::InheritanceConflict {
                    constraint: old.conname.clone(), kind: "NOT ENFORCED", table: child.relname.clone(),
                });
            }
            if !detach && src.contype == "c" && !self.same_check(child, parent, old, &src)?
            {
                return Err(Error::InheritanceMismatch(format!(
                    r#"child table "{}" has different definition for check constraint "{}""#,
                    child.relname, src.conname
                )));
            }
            let mut next = old.clone();
            adjust(&mut next.coninhcount, &mut next.conislocal, detach)?;
            self.change(Some(old), Some(&next))?;
        }
        for (old, next) in columns {
            self.change(Some(old), Some(&next))?;
        }
        Ok(())
    }

    fn same_check(
        self,
        child: &Class,
        parent: &Class,
        old: &Constraint,
        src: &Constraint,
    ) -> Result<bool, Error> {
        let resolver = self.read.resolver();
        let parent = self
            .read
            .cached_relation(parent, || self.read.open(parent))?;
        let target = self.read.cached_relation(child, || self.read.open(child))?;
        let (expr, _) = self.read.check_expression(src)?;
        let expr = AttributeMap::project_expression(&parent, &target, expr, &resolver)?;
        let (bytes, _) = query::codec::encode_expressions(child.oid, vec![expr], &resolver)
            .map_err(|_| Error::InvalidCatalog)?;
        Ok(old.conbin.as_deref().map(str::as_bytes) == Some(bytes.as_slice()))
    }
}

fn adjust(count: &mut i64, local: &mut i64, detach: bool) -> Result<(), Error> {
    if detach {
        if *count <= 0 {
            return Err(Error::InvalidCatalog);
        }
        *count -= 1;
        if *count == 0 {
            *local = 1;
        }
    } else {
        if *count == i64::from(i16::MAX) {
            return Err(Error::InvalidColumnDefinition);
        }
        *count += 1;
    }
    Ok(())
}

pub(super) fn check_child_generation(parent: &Attribute, child: &Attribute) -> Result<(), Error> {
    let name = &parent.attname;
    if parent.attgenerated != child.attgenerated {
        if parent.attgenerated.is_empty() {
            return Err(Error::InheritanceMismatch(format!(
                r#"column "{name}" in child table must not be a generated column"#)));
        }
        if child.attgenerated.is_empty() {
            return Err(Error::InheritanceMismatch(format!(
                r#"column "{name}" in child table must be a generated column"#)));
        }
        return Err(Error::GenerationKind(name.clone(), parent.attgenerated == "v"));
    }
    Ok(())
}
