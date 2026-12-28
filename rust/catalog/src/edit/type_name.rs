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

//! A user-defined type owns an array type. The two OIDs stay fixed even
//! when an explicit name displaces the generated array name.
use super::*;

impl CatalogEdit<'_> {
    pub(super) fn lock_declared_composite(&self, ty: &TypeDefinition) -> Result<Class, Error> {
        let class = self.writer().read.require::<Class>(ty.typrelid)?;
        if class.declared_address() != ObjectAddress::row_type(ty.oid) {
            return Err(Error::WrongObjectType);
        }
        self.require_owner(&class)?;
        self.lock_relation_path(class, catalog_storage::ObjectLockMode::AccessExclusive)
    }

    pub fn change_type_owner(&self, oid: Oid, target: &str) -> Result<(), Error> {
        let read = self.writer().read;
        let ty = self.bound_type(oid)?;
        if !ty.is_declared_scalar() && ty.typtype != "c" {
            return Err(Error::WrongObjectType);
        }
        let owner = read.role_id(target)?;
        if ty.typowner == owner {
            return Ok(());
        }
        if ty.typtype == "c" {
            self.lock_declared_composite(&ty)?;
        } else {
            self.owned_scalar_type(oid, false)?;
        }
        if !self.superuser()? {
            if !read.role_privilege(self.actor, owner, "SET")? {
                return Err(Error::CannotSetRole(target.into()));
            }
            if !read.schema_access(owner, ty.typnamespace, sql_types::postgres::acl::Privileges::CREATE)? {
                let ns = read.require::<Namespace>(ty.typnamespace)?;
                return Err(Error::RelationPermission("schema", ns.nspname));
            }
        }
        self.reassign_object(ObjectAddress::row_type(oid), owner)
    }

    pub fn rename_type(&self, oid: Oid, domain: bool, dest: &str) -> Result<(), Error> {
        check_name(dest)?;
        let w = self.writer();
        let ty = self.bound_type(oid)?;
        if ty.typtype == "c" && !domain {
            let class = self.lock_declared_composite(&ty)?;
            if w.read.class(dest, class.relnamespace)?.is_some() {
                return Err(Error::TableExists);
            }
            return self.rename_class(class, dest);
        }
        let old = self.owned_scalar_type(oid, domain)?;
        let next = TypeDefinition { typname: dest.into(), ..old.clone() };
        w.update_type_pair(&old, &next)
    }
}

impl TypeDefinition {
    pub(crate) fn array_row(&self, name: String) -> Self {
        Self {
            oid: self.typarray,
            typname: name,
            typnamespace: self.typnamespace,
            typtype: "b".into(),
            typrelid: Oid::INVALID,
            typlen: -1,
            typcollation: self.typcollation,
            typcategory: "A".into(),
            typisdefined: 1, typinput: Oid::INVALID, typoutput: Oid::INVALID,
            typmodin: Oid::INVALID, typmodout: Oid::INVALID,
            typalign: (if self.typalign == "d" { "d" } else { "i" }).into(),
            typispreferred: 0,
            typnotnull: 0,
            typbasetype: Oid::INVALID,
            typowner: self.typowner, typdefault: None, typdefaultbin: None, typacl: None,
            typtypmod: -1,
            typelem: self.oid,
            typarray: Oid::INVALID,
        }
    }
}

pub(super) enum TypeOrigin {
    Declared,
    Internal,
}

impl Writer<'_> {
    fn array_name(self, element: &str, namespace: Oid) -> Result<String, Error> {
        // A previous rename in this statement may have claimed the first name.
        let snapshot = self.tx.view()?;
        let read = Reader {
            snapshot: snapshot.as_ref(),
            ..self.read
        };
        for n in 0..=u32::MAX {
            let suffix = if n == 0 {
                String::new()
            } else {
                format!("_{n}")
            };
            let end = element.floor_char_boundary(62 - suffix.len());
            let name = format!("_{}{suffix}", &element[..end]);
            if name != element
                && read
                    .lookup::<TypeDefinition>(Oid(2704), &qualified(&name, namespace))?
                    .is_none()
            {
                return Ok(name);
            }
        }
        Err(Error::IdExhausted)
    }

    fn reserve_type_name(self, name: &str, ns: Oid) -> Result<Option<Oid>, Error> {
        let Some(old) = self.read.lookup::<TypeDefinition>(Oid(2704), &qualified(name, ns))? else {
            return Ok(None);
        };
        if old.oid.0 < crate::FIRST
            || old.typelem == Oid::INVALID
            || self.read.require::<TypeDefinition>(old.typelem)?.typarray != old.oid
        {
            return Err(Error::TypeExists(name.into()));
        }
        let mut moved = old.clone();
        moved.typname = self.array_name(name, ns)?;
        self.change(Some(&old), Some(&moved))?;
        Ok(Some(old.oid))
    }

    pub(super) fn insert_type_pair(self, mut element: TypeDefinition, origin: TypeOrigin) -> Result<(), Error> {
        self.reserve_type_name(&element.typname, element.typnamespace)?;
        element.typarray = self.oid()?;
        let array = element.array_row(self.array_name(&element.typname, element.typnamespace)?);
        if matches!(origin, TypeOrigin::Declared) {
            self.insert_with_defaults(&element, element.typnamespace)?;
        } else {
            self.insert(&element)?;
        }
        self.insert(&array)?;
        self.record_dependency(
            ObjectAddress::row_type(array.oid),
            ObjectAddress::row_type(element.oid),
            DependencyKind::Internal,
        )
    }

    pub(super) fn rename_row_type(self, class: &Class) -> Result<(), Error> {
        let old = self.read.require::<TypeDefinition>(class.reltype)?;
        let mut next = class.row_type();
        next.typarray = old.typarray;
        next.typacl.clone_from(&old.typacl);
        self.update_type_pair(&old, &next)
    }

    pub(super) fn update_type_pair(self, old: &TypeDefinition, next: &TypeDefinition) -> Result<(), Error> {
        let moved = self.reserve_type_name(&next.typname, next.typnamespace)?;
        self.change(Some(old), Some(next))?;
        if moved != Some(old.typarray) {
            let before = self.read.require::<TypeDefinition>(old.typarray)?;
            let after = next.array_row(self.array_name(&next.typname, next.typnamespace)?);
            self.change(Some(&before), Some(&after))?;
        }
        Ok(())
    }
}
