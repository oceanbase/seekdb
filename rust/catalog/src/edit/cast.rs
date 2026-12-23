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
        let mut refs = BTreeSet::new();
        if self.castfunc != Oid::INVALID { refs.insert(ObjectAddress::procedure(self.castfunc)); }
        refs.extend(
            [self.castsource, self.casttarget]
                .into_iter()
                .filter(|&id| id >= Oid(FIRST))
                .map(ObjectAddress::row_type),
        );
        refs
    }

    pub(crate) fn compatible_io(&self, reader: Reader<'_>) -> Result<bool, Error> {
        if self.castmethod != CastMethod::InputOutput || self.castfunc != Oid::INVALID { return Ok(false); }
        let source = reader.require::<TypeDefinition>(self.castsource)?;
        Ok(source.is_base_definition() && source.typisdefined == 1 && reader.base_storage(&source)? == self.casttarget)
    }

    pub(crate) fn compatible_binary(&self, reader: Reader<'_>) -> Result<bool, Error> {
        if self.castmethod != CastMethod::Binary || self.castfunc != Oid::INVALID
            || self.castsource == self.casttarget {
            return Ok(false);
        }
        let layout = |id| -> Result<Option<Oid>, Error> {
            if id < Oid(FIRST) {
                return Ok(Some(id));
            }
            let ty = reader.require::<TypeDefinition>(id)?;
            if ty.is_base_definition() && ty.typisdefined == 1 {
                return reader.base_storage(&ty).map(Some);
            }
            Ok(None)
        };
        match (layout(self.castsource)?, layout(self.casttarget)?) {
            (Some(a), Some(b)) => Ok(super::base_type::compatible_layout(a, b)),
            _ => Ok(false),
        }
    }

    pub(crate) fn validate_function(&self, reader: Reader<'_>, p: &Proc) -> Result<(), Error> {
        use Error::InvalidCast;
        if !(1..=3).contains(&p.pronargs) {
            return Err(InvalidCast(
                "cast function must take one to three arguments",
            ));
        }
        let mut args = p.proargtypes.split_ascii_whitespace();
        let first = args.next().and_then(|s| s.parse().ok()).map(Oid);
        if first != Some(self.castsource)
            && reader.resolver().domain_type(self.castsource)?.is_none_or(|ty| Some(ty.base_type().oid()) != first)
        {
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
        if !p.user_defined() || self.castmethod != CastMethod::Function || args.next().is_some() {
            return Err(Error::UnsupportedConstraint);
        }
        Ok(())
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
        method: sql_types::postgres::routines::CastMethod,
    ) -> Result<(), Error> {
        if method == sql_types::postgres::routines::CastMethod::Binary && !self.superuser()? {
            return Err(Error::PermissionDenied("create a cast WITHOUT FUNCTION"));
        }
        let w = self.writer();
        self.require_cast_owner(source, target)?;
        self.lock_column_types(None, [source, target].into_iter().collect())?;
        if w.read.cast_by_types(source, target)?.is_some() {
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
            castcontext: context,
            castmethod: method.into(),
        };
        if cast.castmethod == CastMethod::Binary {
            if !cast.compatible_binary(w.read)? {
                return Err(Error::InvalidCast("source and target data types are not physically compatible"));
            }
        } else if function == Oid::INVALID {
            if !cast.compatible_io(w.read)? { return Err(Error::UnsupportedConstraint); }
        } else {
            cast.validate_function(w.read, &w.read.require::<Proc>(function)?)?;
        }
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
