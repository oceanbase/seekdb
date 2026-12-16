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
use ::sql_types::postgres::routines::{CallName, ProcedureKind, Routine};

/// Built-ins live in pg_catalog in each database. Compiled statements
/// never own a snapshot or a cache reference.
#[derive(Clone, Copy)]
pub struct Resolver<'s, 'p> {
    reader: Reader<'s>,
    path: SearchPath<'p>,
}

mod aggregate;
mod cast;
mod collation;
mod declaration;
mod definition;
mod namespace;
mod operator;
mod procedure;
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
        }
    }
}

impl Resolver<'_, '_> {
    /// Probe the unique signature first. Only an unresolved call needs
    /// the name prefix of the index, under the same catalog snapshot.
    pub fn candidates(self, name: CallName<'_>, args: &[Option<Oid>]) -> Result<Vec<Routine>> {
        // Zero in pg_operator.oprleft denotes a unary operator. An invalid
        // argument OID must never select it for a binary expression.
        if args.iter().flatten().any(|oid| !oid.is_builtin()) {
            return Err(Error::InvalidCatalog);
        }
        match name {
            CallName::Function(name) => self.function_candidates(name, args),
            CallName::Operator(symbol) => self.operator_candidates(symbol, args),
        }
    }
}
