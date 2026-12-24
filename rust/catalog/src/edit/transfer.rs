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

//! SET SCHEMA preserves object identities and moves names and ownership
//! dependencies in the same catalog transaction.
use super::*;
use catalog_storage::ObjectLockMode::AccessExclusive;

pub enum SchemaObject<'a> {
    Table(TableName<'a>, RelationVersion),
    Composite(TableName<'a>),
    ScalarType { oid: Oid, domain: bool },
    Support(SupportKind, Oid),
    Procedure(Oid),
    Operator(Oid),
    OperatorClass(Oid),
    OperatorFamily(Oid),
}

impl CatalogEdit<'_> {
    pub fn transfer(&self, object: SchemaObject<'_>, schema: &str) -> Result<(), Error> {
        let w = self.writer();
        let ns = match object {
            SchemaObject::Table(..) => self.relation_namespace(w.read, schema)?,
            _ => self.creation_namespace(w.read, schema)?.oid,
        };
        let class = match object {
            SchemaObject::Support(kind, oid) => return kind.transfer(self, oid, ns),
            SchemaObject::Operator(oid) => return self.transfer_operator(oid, ns),
            SchemaObject::OperatorClass(oid) => return self.transfer_operator_class(oid, ns),
            SchemaObject::OperatorFamily(oid) => return self.transfer_operator_family(oid, ns),
            SchemaObject::Procedure(oid) => return self.transfer_function(oid, ns),
            SchemaObject::ScalarType { oid, domain } => return self.transfer_scalar(oid, domain, ns),
            SchemaObject::Composite(name) => self.lock_class(name, "c", AccessExclusive)?,
            SchemaObject::Table(name, expected) => {
                self.lock_expected_relation(name, expected, AccessExclusive, &["r", "p", "v"])?
            }
        };
        if ns == class.relnamespace {
            return Ok(());
        }
        if (class.relpersistence == "t") != temporary_schema(schema) {
            return Err(Error::ProtectedSchema);
        }
        // Index namespace membership is implicit in the base table.
        // Sequences have independent namespace dependencies.
        let mut members = w.read.owned_sequences(ObjectAddress::relation(class.oid))?;
        for index in w.read.children::<IndexEntry>(Oid(2678), class.oid)? {
            members.push(w.read.require::<Class>(index.indexrelid)?);
        }
        members.sort_by_key(|c| c.oid);
        for member in &members {
            self.catalog
                .lock_relation(self.tx, member.oid, AccessExclusive, false)?;
        }
        for before in std::iter::once(&class).chain(&members) {
            if w.read.class(&before.relname, ns)?.is_some() {
                return Err(Error::TableExists);
            }
            let mut after = before.clone();
            after.relnamespace = ns;
            after._revision = before._revision.checked_add(1).ok_or(Error::IdExhausted)?;
            if before.reltype != Oid::INVALID {
                w.rename_row_type(&after)?;
            }
            if !matches!(before.relkind.as_str(), "i" | "I") {
                w.transfer_dependency(
                    before.declared_address(),
                    before.relnamespace,
                    ns,
                )?;
            }
            w.change(Some(before), Some(&after))?;
        }
        for before in w.read.children::<Constraint>(Oid(2665), class.oid)? {
            let after = Constraint {
                connamespace: ns,
                ..before.clone()
            };
            w.change(Some(&before), Some(&after))?;
        }
        Ok(())
    }

    fn transfer_function(&self, oid: Oid, ns: Oid) -> Result<(), Error> {
        self.lock_procedure(oid, AccessExclusive)?;
        let w = self.writer();
        let old = w.read.require::<Proc>(oid)?;
        if !w.read.role_privilege(self.actor, old.proowner, "USAGE")? {
            return Err(Error::NotOwner("function", old.proname));
        }
        if old.pronamespace == ns {
            return Ok(());
        }
        self.check_function_destination(&old, &old.proname, ns)?;
        let next = Proc {
            pronamespace: ns,
            ..old.clone()
        };
        w.transfer_dependency(ObjectAddress::procedure(oid), old.pronamespace, ns)?;
        w.change(Some(&old), Some(&next))
    }

    fn transfer_scalar(&self, oid: Oid, domain: bool, ns: Oid) -> Result<(), Error> {
        let old = self.owned_scalar_type(oid, domain)?;
        if old.typnamespace == ns {
            return Ok(());
        }
        let w = self.writer();
        let oid = old.oid;
        let next = TypeDefinition {
            typnamespace: ns,
            ..old.clone()
        };
        for c in w.read.children::<Constraint>(Oid(2666), oid)? {
            let moved = Constraint { connamespace: ns, ..c.clone() };
            w.change(Some(&c), Some(&moved))?;
        }
        w.transfer_dependency(ObjectAddress::row_type(oid), old.typnamespace, ns)?;
        w.update_type_pair(&old, &next)
    }
}

impl Writer<'_> {
    pub(super) fn transfer_dependency(self, object: ObjectAddress, old: Oid, new: Oid) -> Result<(), Error> {
        let before = self
            .read
            .outgoing(object)?
            .into_iter()
            .find(|d| {
                d.objsubid == 0
                    && d.refclassid == Namespace::DEF.oid
                    && d.refobjid == old
                    && d.deptype == "n"
            })
            .ok_or(Error::InvalidCatalog)?;
        let after = Dependency {
            refobjid: new,
            ..before.clone()
        };
        self.change(Some(&before), Some(&after))
    }
}
