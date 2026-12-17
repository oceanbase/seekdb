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

    /// Check the declaration before asking for a storage codec. PostgreSQL
    /// checks contained types first, including the subtype of a range.
    pub fn check_virtual_type(self, oid: Oid, name: &[u8]) -> Result<()> {
        if oid.is_builtin() {
            return Ok(());
        }
        let mut name = String::from_utf8_lossy(name).into_owned();
        let mut current = oid;
        let mut seen = std::collections::BTreeSet::new();
        loop {
            if !seen.insert(current) {
                return Err(Error::InvalidCatalog);
            }
            let ty = self.reader.require::<TypeDefinition>(current)?;
            let inner = match ty.typtype.as_str() {
                "d" => return Err(Error::VirtualDomain(name)),
                "r" => self.reader.require::<RangeDefinition>(current)?.rngsubtype,
                "m" => self.multirange_owner(current)?.ok_or(Error::InvalidCatalog)?,
                "c" => {
                    // Every user type is rejected. Only the first offending
                    // field can determine the reported column and reason.
                    let field = self.reader.attributes(ty.typrelid)?.into_iter()
                        .find(|a| a.attisdropped == 0 && !a.atttypid.is_builtin());
                    let Some(field) = field else { break };
                    name = field.attname;
                    field.atttypid
                }
                _ => ty.typelem,
            };
            if inner == Oid::INVALID || inner.is_builtin() {
                break;
            }
            current = inner;
        }
        Err(Error::VirtualType(name))
    }

    /// A complete declaration supplies the actual collation. In particular
    /// an indeterminate expression collation (0) must stay indeterminate.
    pub fn resolve_type(self, oid: Oid, typmod: i32, collation: Oid) -> Result<SqlType> {
        let row = self.type_definition(oid)?.ok_or(Error::InvalidCatalog)?;
        if collation != Oid::INVALID {
            if row.typcollation == Oid::INVALID {
                return Err(Error::InvalidCatalog);
            }
            self.reader.require::<Collation>(collation)?.validate()?;
        }
        let ty = if oid.is_builtin() {
            SqlType::from_catalog(oid, typmod, collation)
        } else if row.typtype == "c" && oid >= Oid(FIRST) {
            if typmod != -1 || collation != Oid::INVALID {
                return Err(Error::InvalidCatalog);
            }
            SqlType::composite(oid)
        } else if row.typtype == "d" {
            if typmod != -1 {
                return Err(Error::InvalidCatalog);
            }
            let domains = self.reader.domain_chain(row)?;
            let inner = domains.last().ok_or(Error::InvalidCatalog)?;
            let base = self.resolve_type(inner.typbasetype, inner.typtypmod.try_into()?, collation)?;
            SqlType::domain(oid, base)
        } else if row.typelem != Oid::INVALID
            && self.reader.require::<TypeDefinition>(row.typelem)?.typtype == "c"
        {
            if typmod != -1 || collation != Oid::INVALID {
                return Err(Error::InvalidCatalog);
            }
            SqlType::record_array(oid, row.typelem)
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
    pub(super) fn validate(&self, reader: Reader<'_>) -> Result<()> {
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
            let mut expected = reader.require::<Class>(self.typrelid)?.row_type();
            expected.typarray = self.typarray;
            expected.typacl.clone_from(&self.typacl);
            if expected != *self {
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

impl Collation {
    pub(super) fn validate(&self) -> Result<()> {
        // No fallback for a changed provider, encoding or determinism flag.
        if self.collnamespace != PG_CATALOG
            || self.collencoding != -1
            || self.collisdeterministic != 1
            || !sql_types::postgres::COLLATIONS.iter().any(|&(oid, name, provider)| {
                self.oid == oid && self.collname == name && self.collprovider == provider
            })
        {
            return Err(Error::InvalidCatalog);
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

    /// The unique pg_enum index yields the members in sort order, including
    /// newly inserted positions that differ from the order of their OIDs.
    pub(crate) fn enum_members(self, oid: Oid) -> Result<Vec<EnumMember>> {
        let members = self.children::<EnumMember>(EnumMember::ORDER_INDEX, oid)?;
        if !members.is_sorted_by(|a, b| a.enumsortorder.value() < b.enumsortorder.value())
            || members
                .iter()
                .any(|m| m.enumtypid != oid || m.oid < Oid(FIRST))
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(members)
    }
}

#[cfg(test)]
mod tests;
