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

impl CatalogEdit<'_> {
    /// Match visible slots by attnum. Hidden storage keys may move on rewrite.
    pub fn revision_deletions(
        &self,
        edit: &TableEdit,
        schema: &VersionedColumns,
    ) -> Result<Vec<ObjectAddress>, Error> {
        let read = self.writer().read;
        let oid = edit.before.oid;
        let mut roots = Vec::new();
        let mut next = schema.columns.iter().filter(|c| c.definition.visible);
        for (i, old) in edit
            .table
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
                roots.push(ObjectAddress::column(oid, num)?);
                continue;
            }
            if old.definition.storage.has_current_default
                && !new.definition.storage.has_current_default
            {
                let default = read
                    .lookup::<DefaultExpr>(Oid(2656), &pair(oid, num))?
                    .ok_or(Error::InvalidCatalog)?;
                roots.push(ObjectAddress::default_expr(default.oid));
            }
            if !old.definition.nullable && new.definition.nullable {
                let mut required = None;
                for dep in read.incoming(ObjectAddress::column(oid, num)?)? {
                    if dep.classid == Constraint::DEF.oid
                        && read.require::<Constraint>(dep.objid)?.contype == "n"
                    {
                        required = Some(ObjectAddress::constraint(dep.objid));
                        break;
                    }
                }
                roots.push(required.ok_or(Error::InvalidCatalog)?);
            }
        }
        Ok(roots)
    }
}

impl Writer<'_> {
    pub(super) fn attributes(
        self,
        resolver: crate::Resolver<'_, '_>,
        class: &Class,
        schema: &VersionedColumns,
        names: &[NotNullName],
    ) -> Result<(), Error> {
        let previous = if class._revision == 1 {
            Vec::new()
        } else {
            self.read.attributes(class.oid)?
        };
        for (i, column) in schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .enumerate()
        {
            let old = previous.get(i);
            let a = Attribute::new(class.oid, i + 1, column)?;
            if a.attisdropped == 0
                && old.is_some_and(|prev| {
                    (prev.atttypid, prev.atttypmod, prev.attcollation)
                        != (a.atttypid, a.atttypmod, a.attcollation)
                })
                && self
                    .read
                    .incoming(ObjectAddress::column(class.oid, a.attnum)?)?
                    .iter()
                    .any(|dep| dep.classid == Rewrite::DEF.oid)
            {
                return Err(Error::ColumnUsedByView);
            }
            if a.attisdropped == 0 && old.is_none_or(|old| old.atttypid != a.atttypid) {
                let builtin = sql_types::postgres::Builtin::from_oid(a.atttypid)
                    .ok_or(Error::InvalidCatalog)?;
                if resolver.builtin_type(builtin.name())? != Some(builtin) {
                    return Err(Error::InvalidCatalog);
                }
            }
            if old != Some(&a) {
                self.change(old, Some(&a))?;
            }
            if a.attisdropped != 0 {
                continue;
            }
            let was_required = old.is_some_and(|o| o.attisdropped == 0 && o.attnotnull != 0);
            let required = a.attnotnull != 0 && a.attisdropped == 0;
            if required && !was_required {
                let explicit = names.iter().find(|n| n.column == a.attname.as_bytes());
                let conname = match explicit {
                    Some(n) => {
                        self.object_name(class, &n.constraint, false, NameScope::Constraint)?
                    }
                    None => self.object_name(
                        class,
                        &format!("{}_{}_not_null", class.relname, a.attname),
                        true,
                        NameScope::Constraint,
                    )?,
                };
                let oid = self.oid()?;
                self.insert(&Constraint {
                    oid,
                    conname,
                    connamespace: class.relnamespace,
                    contype: "n".into(),
                    conrelid: class.oid,
                    conindid: Oid::INVALID,
                })?;
                self.record_dependency(
                    ObjectAddress::constraint(oid),
                    ObjectAddress::column(class.oid, a.attnum)?,
                    DependencyKind::Auto,
                )?;
            }
            let default = if a.atthasdef != 0 && old.is_some_and(|a| a.atthasdef != 0) {
                Some(
                    self.read
                        .lookup::<DefaultExpr>(Oid(2656), &pair(a.attrelid, a.attnum))?
                        .ok_or(Error::InvalidCatalog)?,
                )
            } else {
                None
            };
            if a.atthasdef != 0 {
                let new = DefaultExpr {
                    oid: match &default {
                        Some(d) => d.oid,
                        None => self.oid()?,
                    },
                    adrelid: class.oid,
                    adnum: a.attnum,
                    adbin: column.definition.storage.current_default.clone(),
                };
                if default.as_ref() != Some(&new) {
                    self.change(default.as_ref(), Some(&new))?;
                    if default.is_none() {
                        self.record_dependency(
                            ObjectAddress::default_expr(new.oid),
                            ObjectAddress::column(class.oid, a.attnum)?,
                            DependencyKind::Auto,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }
}
