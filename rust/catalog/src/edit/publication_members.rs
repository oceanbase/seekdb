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

//! Publication membership follows object identity. Namespace membership is
//! resolved at read time, so SET SCHEMA never copies explicit subscriptions.
use super::*;
use catalog_storage::{ObjectLockKind, ObjectLockMode};
use std::collections::BTreeSet;

pub struct PublicationOptions {
    pub all_tables: bool,
    pub all_sequences: bool,
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
    pub truncate: bool,
    pub via_root: bool,
}

pub struct PublicationTable<'a> {
    pub name: TableName<'a>,
    pub columns: Vec<&'a str>,
}

impl CatalogEdit<'_> {
    pub fn create_publication(
        &self,
        name: &str,
        tables: &[PublicationTable<'_>],
        schemas: &[&str],
        options: PublicationOptions,
    ) -> Result<(), Error> {
        check_name(name)?;
        if self.actor != role::SUPERUSER {
            return Err(Error::PermissionDenied("create publication"));
        }
        let w = self.writer();
        if w.read
            .lookup::<Publication>(Oid(6111), name.as_bytes())?
            .is_some()
        {
            return Err(Error::PublicationExists(name.into()));
        }
        let oid = w.oid()?;
        w.insert(&Publication {
            oid,
            pubname: name.into(),
            pubowner: self.actor,
            puballtables: options.all_tables.into(),
            puballsequences: options.all_sequences.into(),
            pubinsert: options.insert.into(),
            pubupdate: options.update.into(),
            pubdelete: options.delete.into(),
            pubtruncate: options.truncate.into(),
            pubviaroot: options.via_root.into(),
            pubgencols: "n".into(),
        })?;
        let publication = ObjectAddress::whole(Publication::DEF.oid, oid);
        let mut members = BTreeSet::new();
        let mut record = |address, target, kind, label: &str| {
            if !members.insert(target) {
                return Err(Error::DuplicatePublicationMember(
                    kind,
                    label.into(),
                    name.into(),
                ));
            }
            w.record_dependency(address, publication, DependencyKind::Auto)?;
            w.record_dependency(address, target, DependencyKind::Auto)
        };
        for schema in schemas {
            let ns = self.lock_namespace(w.read, schema, false)?;
            let member = w.oid()?;
            record(
                ObjectAddress::whole(PublicationNamespace::DEF.oid, member),
                ObjectAddress::namespace(ns.oid),
                "schema",
                schema,
            )?;
            w.insert(&PublicationNamespace {
                oid: member,
                pnpubid: oid,
                pnnspid: ns.oid,
            })?;
        }
        for member in tables {
            let table = member.name;
            let class =
                self.lock_definition(table, &["r", "p"], ObjectLockMode::ShareUpdateExclusive)?;
            if class.relpersistence != "p" {
                return Err(Error::UnsupportedConstraint);
            }
            let id = w.oid()?;
            let address = ObjectAddress::whole(PublicationRelation::DEF.oid, id);
            let mut numbers = BTreeSet::new();
            if !member.columns.is_empty() {
                if !schemas.is_empty() {
                    return Err(Error::PublicationColumnList(
                        table.schema.into(), table.table.into(), name.into(),
                    ));
                }
                if class.relkind == "p" && !options.via_root {
                    return Err(Error::UnsupportedConstraint);
                }
                for &column in &member.columns {
                    let attr = w.read.lookup::<Attribute>(Oid(2658), &relation_name_key(class.oid, column))?
                        .filter(|a| a.attisdropped == 0 && a.attnum > 0)
                        .ok_or_else(|| Error::UnknownAttribute(column.into(), table.table.into()))?;
                    if !numbers.insert(attr.attnum) {
                        return Err(Error::DuplicateColumn);
                    }
                    w.record_dependency(
                        address,
                        ObjectAddress::column(class.oid, attr.attnum)?,
                        DependencyKind::Normal,
                    )?;
                }
            }
            record(
                address,
                ObjectAddress::relation(class.oid),
                "table",
                table.table,
            )?;
            w.insert(&PublicationRelation {
                oid: id,
                prpubid: oid,
                prrelid: class.oid,
                prqual: None,
                prattrs: (!numbers.is_empty()).then(|| {
                    numbers.iter().map(ToString::to_string).collect::<Vec<_>>().join(" ")
                }),
                prexcept: 0,
            })?;
        }
        Ok(())
    }

    pub fn lock_publication_for_drop(&self, name: &str) -> Result<Option<ObjectAddress>, Error> {
        let Some(row) = self
            .writer()
            .read
            .lookup::<Publication>(Oid(6111), name.as_bytes())?
        else {
            return Ok(None);
        };
        if self.actor != role::SUPERUSER && self.actor != row.pubowner {
            return Err(Error::NotOwner("publication", name.into()));
        }
        self.lock_record(
            &row,
            ObjectLockKind::Publication,
            ObjectLockMode::AccessExclusive,
        )?;
        Ok(Some(ObjectAddress::whole(Publication::DEF.oid, row.oid)))
    }
}
