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
use catalog_storage::{ObjectLockKind, ObjectLockMode};
use sql_types::postgres::routines::Coercion;
use std::collections::BTreeSet;

impl Cast {
    pub(crate) fn address(&self) -> ObjectAddress {
        ObjectAddress::whole(Self::DEF.oid, self.oid)
    }

    pub(crate) fn references(&self) -> BTreeSet<ObjectAddress> {
        let mut refs = BTreeSet::from([ObjectAddress::procedure(self.castfunc)]);
        refs.extend(
            [self.castsource, self.casttarget]
                .into_iter()
                .filter(|&id| id >= Oid(FIRST))
                .map(ObjectAddress::row_type),
        );
        refs
    }

    pub(crate) fn context(&self) -> Result<Coercion, Error> {
        match self.castcontext.as_str() {
            "i" => Ok(Coercion::Implicit),
            "a" => Ok(Coercion::Assignment),
            "e" => Ok(Coercion::Explicit),
            _ => Err(Error::InvalidCatalog),
        }
    }

    pub(crate) fn validate_function(&self, p: &Proc) -> Result<(), Error> {
        use Error::InvalidCast;
        if !(1..=3).contains(&p.pronargs) {
            return Err(InvalidCast(
                "cast function must take one to three arguments",
            ));
        }
        let mut args = p.proargtypes.split_ascii_whitespace();
        if args.next() != Some(self.castsource.to_string().as_str()) {
            return Err(InvalidCast(
                "argument of cast function must match or be binary-coercible from source data type",
            ));
        }
        if p.pronargs >= 2 && args.next() != Some(Oid::INT4.to_string().as_str()) {
            return Err(InvalidCast(
                "second argument of cast function must be type integer",
            ));
        }
        if p.pronargs == 3 && args.next() != Some(Oid::BOOL.to_string().as_str()) {
            return Err(InvalidCast(
                "third argument of cast function must be type boolean",
            ));
        }
        if p.prorettype != self.casttarget {
            return Err(InvalidCast("return data type of cast function must match or be binary-coercible to target data type"));
        }
        if p.proretset != 0 {
            return Err(InvalidCast("cast function must not return a set"));
        }
        if self.castsource == self.casttarget {
            return Err(InvalidCast(
                "source data type and target data type are the same",
            ));
        }
        if !p.user_defined() || self.castmethod != "f" || args.next().is_some() {
            return Err(Error::UnsupportedConstraint);
        }
        Ok(())
    }
}

impl Reader<'_> {
    pub(crate) fn cast_row(self, source: Oid, target: Oid) -> Result<Option<Cast>, Error> {
        self.lookup::<Cast>(Oid(2661), &pair(source, target.into()))
    }
}

impl CatalogEdit<'_> {
    fn require_cast_owner(&self, source: Oid, target: Oid) -> Result<(), Error> {
        let r = self.writer().read;
        for oid in [source, target] {
            let ty = r.require::<TypeDefinition>(oid)?;
            if r.role_privilege(self.actor, ty.typowner, "USAGE")? {
                return Ok(());
            }
        }
        let resolver = r.resolver().with_search_path(self.path);
        Err(Error::CastOwnership(
            resolver.format_type(source, None)?,
            resolver.format_type(target, None)?,
        ))
    }

    pub fn stage_cast(
        &self,
        source: Oid,
        target: Oid,
        function: Oid,
        context: Coercion,
    ) -> Result<(), Error> {
        let w = self.writer();
        self.require_cast_owner(source, target)?;
        self.lock_column_types(None, [source, target].into_iter().collect())?;
        if w.read.cast_row(source, target)?.is_some() {
            let resolver = w.read.resolver().with_search_path(self.path);
            return Err(Error::CastExists(
                resolver.format_type(source, None)?,
                resolver.format_type(target, None)?,
            ));
        }
        if function >= Oid(FIRST) {
            self.lock_procedure(function, ObjectLockMode::AccessShare)?;
        }
        let cast = Cast {
            oid: w.oid()?,
            castsource: source,
            casttarget: target,
            castfunc: function,
            castcontext: context.code().into(),
            castmethod: "f".into(),
        };
        cast.validate_function(&w.read.require::<Proc>(function)?)?;
        w.insert(&cast)?;
        for target in cast.references() {
            w.record_dependency(cast.address(), target, DependencyKind::Normal)?;
        }
        Ok(())
    }

    pub(super) fn lock_cast(&self, oid: Oid) -> Result<Cast, Error> {
        let row = self.writer().read.require::<Cast>(oid)?;
        self.lock_record(
            &row,
            ObjectLockKind::SchemaMember,
            ObjectLockMode::AccessExclusive,
        )?;
        Ok(row)
    }

    pub fn cast_for_drop(&self, oid: Oid) -> Result<ObjectAddress, Error> {
        let cast = self.lock_cast(oid)?;
        self.require_cast_owner(cast.castsource, cast.casttarget)?;
        if oid < Oid(FIRST) {
            let resolver = self.writer().read.resolver().with_search_path(self.path);
            return Err(Error::SystemCast(resolver.cast_label(oid)?));
        }
        Ok(cast.address())
    }
}
