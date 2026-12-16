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

//! Snapshot-scoped SQL name and OID resolution. The storage reader owns
//! index selection. Each catalog module validates its own declarations.

use super::*;
use ::sql_types::postgres::{
    identifier,
    routines::{CallName, Coercion, ProcedureKind, Routine, Volatility},
    DateStyle,
};

/// Built-ins live in pg_catalog in each database. Compiled statements
/// never own a snapshot or a cache reference.
#[derive(Clone, Copy)]
pub struct Resolver<'s, 'p> {
    reader: Reader<'s>,
    path: SearchPath<'p>,
    date_style: DateStyle,
    // Used only while checking stored programs against a proposed ALTER.
    projected: Option<(Oid, &'s query::codec::RecordFields)>,
}

mod aggregate;
mod cast;
mod collation;
mod declaration;
mod definition;
mod deparse;
mod describe;
mod metadata;
mod namespace;
mod operator;
mod partition_def;
mod procedure;
mod routine;
#[cfg(test)]
mod tests;

pub use namespace::{ResolvedRelation, SearchPath};

impl<'a> DatabaseCatalog<'a> {
    pub fn with_cache(self, cache: &'a Cache) -> Self {
        Self {
            cache: Some(cache),
            ..self
        }
    }

    pub fn resolver<'s>(self, snapshot: &'s dyn View) -> Resolver<'s, 'static>
    where
        'a: 's,
    {
        let reader = match self.cache {
            Some(cache) => cache.reader(self, snapshot),
            None => self.local(snapshot),
        };
        reader.resolver()
    }
}

impl<'s> Reader<'s> {
    pub(crate) fn resolver(self) -> Resolver<'s, 'static> {
        Resolver {
            reader: self,
            path: SearchPath::empty(),
            date_style: DateStyle::Iso,
            projected: None,
        }
    }
}

impl Resolver<'_, '_> {
    pub fn builtin_type(self, name: &str) -> Result<Option<Oid>> {
        let Some(row) = self
            .reader
            .lookup::<TypeDefinition>(Oid(2704), &qualified(name, PG_CATALOG))?
        else {
            return Ok(None);
        };
        let ty = Oid::as_builtin(row.oid).ok_or(Error::InvalidCatalog)?;
        if row.typtype != (if ty.pseudo() { "p" } else { "b" })
            || row.typlen != i64::from(ty.len_bytes())
            || row.typcollation != ty.sql_type().collation_oid()
            || ty.name() != name
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(Some(ty))
    }

    pub fn cast(self, from: Oid, to: Oid) -> Result<Option<Coercion>> {
        let key = pair(from, to.into());
        let Some(row) = self.reader.lookup::<Cast>(Oid(2661), &key)? else {
            return Ok(None);
        };
        // Several casts share a conversion function through binary-compatible
        // arguments. Validate the complete edge before dispatch.
        let declaration = sql_types::postgres::routines::CASTS
            .iter()
            .find(|cast| cast.oid == row.oid)
            .ok_or(Error::InvalidCatalog)?;
        if declaration.source != from
            || declaration.target != to
            || declaration.function != row.castfunc
            || row.castmethod != declaration.method()
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(Some(match row.castcontext.as_str() {
            "i" => Coercion::Implicit,
            "a" => Coercion::Assignment,
            "e" => Coercion::Explicit,
            _ => return Err(Error::InvalidCatalog),
        }))
    }

    pub fn type_preference(self, ty: Oid) -> Result<(u8, bool)> {
        let row = self.reader.require::<TypeDefinition>(ty)?;
        let [category] = *row.typcategory.as_bytes() else {
            return Err(Error::InvalidCatalog);
        };
        Ok((category, row.typispreferred != 0))
    }

    /// Probe the unique signature first. Only an unresolved call needs
    /// the name prefix of the index, under the same catalog snapshot.
    pub fn candidates(self, name: CallName<'_>, args: &[Option<Oid>]) -> Result<Vec<Routine>> {
        for &oid in args.iter().flatten() {
            if !oid.is_builtin() && self.type_definition(oid)?.is_none() {
                return Err(Error::InvalidCatalog);
            }
        }
        match name {
            CallName::Function(name) => self.builtin_candidates(name, args),
            CallName::Operator(symbol) => self.operator_candidates(symbol, args),
        }
    }
}

impl Resolver<'_, '_> {
    /// ON CONSTRAINT names a constraint owned by the target relation. A
    /// standalone unique index is eligible for column inference only.
    pub fn unique_constraint_index(self, oid: Oid, name: &[u8]) -> Result<Oid> {
        let constraint = self.reader.children::<Constraint>(Oid(2665), oid)?.into_iter()
            .find(|c| c.conname.as_bytes() == name).ok_or(Error::ConstraintNotFound)?;
        if !matches!(constraint.contype.as_str(), "p" | "u") {
            return Err(Error::WrongObjectType.into());
        }
        if constraint.condeferrable != 0 {
            return Err(Error::UnsupportedConstraint.into());
        }
        Ok(constraint.conindid)
    }

    pub fn validated_checks(self, oid: Oid) -> Result<Vec<query::Expr>> {
        self.reader.children::<Constraint>(Oid(2665), oid)?.into_iter()
            .filter(|c| c.contype == "c" && c.convalidated != 0 && c.conenforced != 0)
            .map(|c| self.reader.check_expression(&c).map(|(expr, _)| expr))
            .collect()
    }

    pub(crate) fn checks(self, oid: Oid) -> Result<Vec<(String, query::Expr)>> {
        self.reader
            .children::<Constraint>(Oid(2665), oid)?
            .into_iter()
            .filter(|row| row.contype == "c" && row.conenforced != 0)
            .map(|row| {
                let (expr, _) = self.reader.check_expression(&row)?;
                Ok((row.conname, expr))
            })
            .collect()
    }
}
