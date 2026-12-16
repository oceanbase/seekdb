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

//! Recover an immutable declaration from records visible to the binder.

use super::*;
use ::sql_types::SqlType;

impl Resolver<'_, '_> {
    pub fn builtin_type(self, name: &str) -> Result<Option<Oid>> {
        Ok(self.named_type(PG_CATALOG, name)?.and_then(Oid::as_builtin))
    }

    pub fn type_oid(self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        self.lookup_oid(schema, |ns| self.named_type(ns, name))
    }

    fn named_type(self, ns: Oid, name: &str) -> Result<Option<Oid>> {
        let Some(row) = self.reader.type_by_name(name, ns)? else {
            return Ok(None);
        };
        if row.typname != name || row.typnamespace != ns {
            return Err(Error::InvalidCatalog);
        }
        row.validate(self.reader)?;
        Ok(Some(row.oid))
    }

    pub fn type_preference(self, ty: Oid) -> Result<(u8, bool)> {
        let row = self.type_definition(ty)?.ok_or(Error::InvalidCatalog)?;
        let [category] = *row.typcategory.as_bytes() else {
            return Err(Error::InvalidCatalog);
        };
        Ok((category, row.typispreferred != 0))
    }

    /// The visible pg_type row, including definitions without a local codec.
    pub fn type_definition(self, oid: Oid) -> Result<Option<TypeDefinition>> {
        if oid == Oid::INVALID {
            return Err(Error::InvalidCatalog);
        }
        let row = self.reader.get::<TypeDefinition>(oid)?;
        if let Some(row) = &row {
            row.validate(self.reader)?;
        }
        Ok(row)
    }

    /// A complete declaration supplies the actual collation. In particular
    /// an indeterminate expression collation (0) must stay indeterminate.
    pub fn resolve_type(self, oid: Oid, typmod: i32, collation: Oid) -> Result<SqlType> {
        let row = self.type_definition(oid)?.ok_or(Error::InvalidCatalog)?;
        if collation != Oid::INVALID {
            if row.typcollation == Oid::INVALID {
                return Err(Error::InvalidCatalog);
            }
            self.check_collation(collation)?;
        }
        let ty = if oid.is_builtin() {
            SqlType::from_catalog(oid, typmod, collation)
        } else if row.typtype == "e" {
            if typmod != -1 {
                return Err(Error::InvalidCatalog);
            }
            return self.reader.named_enum(oid);
        } else {
            SqlType::opaque(oid, typmod, collation)
        };
        ty.ok_or(Error::InvalidCatalog)
    }

    pub fn with_collation(self, source: &SqlType, oid: Oid) -> Result<SqlType> {
        if oid == Oid::INVALID {
            return Err(Error::InvalidCatalog);
        }
        let declaration = self.resolve_type(source.oid(), source.typmod(), oid)?;
        if source.builtin().is_some() {
            // Keep character and TEXT bounds that a PG typmod cannot express.
            source.with_collation_oid(oid).ok_or(Error::InvalidCatalog)
        } else {
            Ok(declaration)
        }
    }
}

impl TypeDefinition {
    fn validate(&self, reader: Reader<'_>) -> Result<()> {
        check_name(&self.typname)?;
        if self.oid == Oid::INVALID
            || self.typnamespace == Oid::INVALID
            || self.typcategory.len() != 1
            || !matches!(self.typispreferred, 0 | 1)
            || !matches!(self.typlen, -2 | -1 | 1..=32767)
            || (self.typtype == "c") != (self.typrelid != Oid::INVALID)
        {
            return Err(Error::InvalidCatalog);
        }
        if let Some(ty) = self.oid.as_builtin() {
            if self.typnamespace != PG_CATALOG
                || self.typname != ty.name()
                || self.typtype != (if ty.pseudo() { "p" } else { "b" })
                || self.typlen != i64::from(ty.len_bytes())
                || self.typcollation != ty.default_collation()
            {
                return Err(Error::InvalidCatalog);
            }
        } else if self.typtype == "c" {
            if reader.require::<Class>(self.typrelid)?.row_type() != *self {
                return Err(Error::InvalidCatalog);
            }
        } else {
            if self.oid < Oid(FIRST)
                || !matches!(self.typtype.as_str(), "b" | "e" | "d" | "r" | "m" | "p")
            {
                return Err(Error::InvalidCatalog);
            }
            reader.require::<Namespace>(self.typnamespace)?;
            if self.typtype == "e"
                && (self.typcategory != "E"
                    || self.typlen != 4
                    || self.typcollation != Oid::INVALID)
            {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(())
    }
}

impl Reader<'_> {
    fn named_enum(self, oid: Oid) -> Result<SqlType> {
        let load = || {
            let members = self.enum_members(oid)?;
            SqlType::named_enum(oid, members.into_iter().map(|m| (m.oid, m.enumlabel)))
                .ok_or(Error::InvalidCatalog)
        };
        let Some(cache) = self.cache else {
            return load();
        };
        let tablet = EnumMember::DEF.secondary(self.db, EnumMember::ORDER_INDEX)?;
        cache.load(self.snapshot, tablet, &i64::from(oid).to_be_bytes(), load)
    }
}

#[cfg(test)]
mod tests;
