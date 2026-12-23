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

//! Conversion and text search support objects have distinct catalog rows,
//! but share the (name, namespace) identity and lifetime protocol.
use super::*;
use catalog_storage::{
    ObjectLockKind::SchemaMember,
    ObjectLockMode::{AccessExclusive, AccessShare},
};
use sql_types::postgres::identifier::quote;
use std::collections::BTreeSet;

pub enum SupportDefinition {
    Conversion {
        from: i64,
        to: i64,
        procedure: Oid,
    },
    Parser {
        start: Oid,
        token: Oid,
        end: Oid,
        types: Oid,
    },
    Configuration {
        parser: Oid,
    },
    Template {
        init: Oid,
        lexize: Oid,
    },
    Dictionary {
        template: Oid,
        options: Option<String>,
    },
}

trait Member: Record<Key = Oid> + PartialEq {
    const KIND: SupportKind;
    fn name(&self) -> &str;
    fn namespace(&self) -> Oid;
    fn set_namespace(&mut self, ns: Oid);
    fn reference(&self) -> Option<ObjectAddress> {
        None
    }
    fn address(&self) -> ObjectAddress {
        ObjectAddress::whole(Self::DEF.oid, self.key())
    }
}

macro_rules! members {
    ($($kind:ident $label:literal $row:ident $name:ident $ns:ident $index:literal $(=> $target:ident $id:ident)?;)+) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum SupportKind { $($kind,)+ }
        $(impl Member for $row {
            const KIND: SupportKind = SupportKind::$kind;
            fn name(&self) -> &str { &self.$name }
            fn namespace(&self) -> Oid { self.$ns }
            fn set_namespace(&mut self, ns: Oid) { self.$ns = ns; }
            $(fn reference(&self) -> Option<ObjectAddress> {
                Some(ObjectAddress::whole($target::DEF.oid, self.$id))
            })?
        })+
        impl SupportKind {
            pub fn label(self) -> &'static str { match self { $(Self::$kind => $label,)+ } }
            pub(crate) fn from_class(class: Oid) -> Option<Self> {
                $(if $row::DEF.oid == class { return Some(Self::$kind); })+
                None
            }
            pub(crate) fn lookup(self, reader: Reader<'_>, key: &[u8]) -> Result<Option<Oid>, Error> {
                match self { $(Self::$kind => Ok(reader.lookup::<$row>(Oid($index), key)?.map(|r| r.oid)),)+ }
            }
            pub(super) fn lock(self, edit: &CatalogEdit<'_>, oid: Oid) -> Result<ObjectAddress, Error> {
                match self { $(Self::$kind => {
                    let row = edit.writer().read.require::<$row>(oid)?;
                    edit.lock_record(&row, SchemaMember, AccessExclusive)?;
                    Ok(row.address())
                },)+ }
            }
            pub(super) fn transfer(self, edit: &CatalogEdit<'_>, oid: Oid, ns: Oid) -> Result<(), Error> {
                match self { $(Self::$kind => edit.move_member::<$row>(oid, ns),)+ }
            }
            pub(super) fn remove(self, w: Writer<'_>, oid: Oid) -> Result<(), Error> {
                match self { $(Self::$kind => w.remove(&w.read.require::<$row>(oid)?),)+ }
            }
            pub(super) fn describe(self, r: Reader<'_>, oid: Oid) -> Result<String, Error> {
                let (ns, name) = match self { $(Self::$kind => {
                    let row = r.require::<$row>(oid)?;
                    (row.namespace(), row.$name)
                },)+ };
                let schema = r.require::<Namespace>(ns)?;
                Ok(format!("{} {}.{}", self.label(), quote(schema.nspname), quote(name)))
            }
        }
        impl Reader<'_> {
            pub(crate) fn verify_members(self, edges: &mut BTreeSet<crate::DependencyEdge>) -> Result<(), Error> {
                $(for row in self.all::<$row>()? {
                    check_name(row.name())?;
                    self.require::<Namespace>(row.namespace())?;
                    if row.key() < Oid(crate::FIRST) {
                        // Seed::seed verifies the complete pinned row, including callbacks.
                        if row.namespace() != crate::PG_CATALOG { return Err(Error::InvalidCatalog); }
                        continue;
                    }
                    $(self.require::<$target>(row.$id)?;)?
                    for edge in member_edges(&row) {
                        if !edges.remove(&edge) { return Err(Error::InvalidCatalog); }
                    }
                })+
                Ok(())
            }
        }
    }
}

members! {
    Conversion "conversion" Conversion conname connamespace 2669;
    Parser "text search parser" TextParser prsname prsnamespace 3606;
    Configuration "text search configuration" TextConfig cfgname cfgnamespace 3608 => TextParser cfgparser;
    Template "text search template" TextTemplate tmplname tmplnamespace 3766;
    Dictionary "text search dictionary" TextDictionary dictname dictnamespace 3604 => TextTemplate dicttemplate;
}

fn member_edges(row: &impl Member) -> impl Iterator<Item = crate::DependencyEdge> {
    let dependent = row.address();
    std::iter::once(ObjectAddress::namespace(row.namespace()))
        .chain(row.reference())
        .map(move |referenced| crate::DependencyEdge {
            dependent,
            referenced,
            kind: DependencyKind::Normal,
        })
}

impl CatalogEdit<'_> {
    fn ensure_free(&self, row: &impl Member, kind: SupportKind) -> Result<(), Error> {
        let key = qualified(row.name(), row.namespace());
        if kind.lookup(self.writer().read, &key)?.is_some() {
            return Err(Error::MemberExists(kind.label(), row.name().into()));
        }
        Ok(())
    }

    fn insert_member<T: Member>(&self, row: T) -> Result<(), Error> {
        let w = self.writer();
        self.ensure_free(&row, T::KIND)?;
        w.insert(&row)?;
        for dep in member_edges(&row) {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        Ok(())
    }

    fn move_member<T: Member>(&self, oid: Oid, ns: Oid) -> Result<(), Error> {
        let w = self.writer();
        if oid < Oid(crate::FIRST) { return Err(Error::ProtectedSchema); }
        let old = w.read.require::<T>(oid)?;
        self.lock_record(&old, SchemaMember, AccessExclusive)?;
        if old.namespace() == ns {
            return Ok(());
        }
        let mut next = old.clone();
        next.set_namespace(ns);
        self.ensure_free(&next, T::KIND)?;
        w.transfer_dependency(old.address(), old.namespace(), ns)?;
        w.change(Some(&old), Some(&next))
    }

    pub fn support_for_drop(&self, kind: SupportKind, oid: Oid) -> Result<ObjectAddress, Error> {
        if oid < Oid(crate::FIRST) { return Err(Error::ProtectedSchema); }
        kind.lock(self, oid)
    }

    pub fn stage_support(
        &self,
        name: TableName<'_>,
        definition: SupportDefinition,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?.oid;
        let oid = w.oid()?;
        let name = name.table.to_owned();
        match definition {
            SupportDefinition::Conversion {
                from,
                to,
                procedure,
            } => self.insert_member(Conversion {
                oid,
                conname: name,
                connamespace: ns,
                conowner: self.actor,
                conforencoding: from,
                contoencoding: to,
                conproc: procedure,
                condefault: 0,
            }),
            SupportDefinition::Parser {
                start,
                token,
                end,
                types,
            } => self.insert_member(TextParser {
                oid,
                prsname: name,
                prsnamespace: ns,
                prsstart: start,
                prstoken: token,
                prsend: end,
                prsheadline: Oid::INVALID,
                prslextype: types,
            }),
            SupportDefinition::Configuration { parser } => {
                self.lock_record(
                    &w.read.require::<TextParser>(parser)?,
                    SchemaMember,
                    AccessShare,
                )?;
                self.insert_member(TextConfig {
                    oid,
                    cfgname: name,
                    cfgnamespace: ns,
                    cfgowner: self.actor,
                    cfgparser: parser,
                })
            }
            SupportDefinition::Template { init, lexize } => self.insert_member(TextTemplate {
                oid,
                tmplname: name,
                tmplnamespace: ns,
                tmplinit: init,
                tmpllexize: lexize,
            }),
            SupportDefinition::Dictionary { template, options } => {
                self.lock_record(
                    &w.read.require::<TextTemplate>(template)?,
                    SchemaMember,
                    AccessShare,
                )?;
                self.insert_member(TextDictionary {
                    oid,
                    dictname: name,
                    dictnamespace: ns,
                    dictowner: self.actor,
                    dicttemplate: template,
                    dictinitoption: options,
                })
            }
        }
    }
}
