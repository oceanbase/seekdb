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
use ::sql_types::{postgres::range::RangeOrder, SqlType};

impl Resolver<'_, '_> {
    pub fn builtin_type(self, name: &str) -> Result<Option<Oid>> {
        Ok(self.named_type(PG_CATALOG, name)?.and_then(Oid::as_builtin))
    }

    pub(super) fn named_type(self, ns: Oid, name: &str) -> Result<Option<Oid>> {
        let Some(row) = self.reader.type_by_name(name, ns)? else {
            return Ok(None);
        };
        if row.typname != name || row.typnamespace != ns {
            return Err(Error::InvalidCatalog);
        }
        row.validate(self.reader)?;
        Ok(Some(row.oid))
    }

    pub fn range_type(self, oid: Oid) -> Result<Option<SqlType>> {
        if oid.is_range() {
            return Ok(Some(oid.sql_type()));
        }
        if oid < Oid(crate::FIRST) || !self.type_definition(oid)?.is_some_and(|t| matches!(t.typtype.as_str(), "r" | "m")) {
            return Ok(None);
        }
        self.resolve_type(oid, -1, Oid::INVALID).map(Some)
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

    /// Function signatures carry an OID without an explicit typmod or collation.
    pub fn function_type(self, oid: Oid) -> Result<SqlType> {
        match oid.as_builtin() {
            Some(ty) => Ok(ty.sql_type()),
            None => self.resolve_type(oid, -1, Oid::INVALID),
        }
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
        } else if row.typtype == "c" && oid >= Oid(FIRST) {
            if typmod != -1 || collation != Oid::INVALID {
                return Err(Error::InvalidCatalog);
            }
            SqlType::composite(oid)
        } else if row.is_base_definition() && row.typisdefined == 1 {
            let storage = self.reader.base_storage(&row)?;
            SqlType::domain(oid, self.resolve_type(storage, typmod, collation)?)
        } else if row.typtype == "d" {
            if typmod != -1 {
                return Err(Error::InvalidCatalog);
            }
            let domains = self.reader.domain_chain(row)?;
            let inner = domains.last().ok_or(Error::InvalidCatalog)?;
            let base = self.resolve_type(inner.typbasetype, inner.typtypmod.try_into()?, collation)?;
            SqlType::domain(oid, base)
        } else if row.typelem != Oid::INVALID {
            let element = self.reader.require::<TypeDefinition>(row.typelem)?;
            match element.typtype.as_str() {
                "e" if typmod == -1 && collation == Oid::INVALID =>
                    SqlType::enum_array(oid, self.reader.named_enum(row.typelem)?),
                "c" | "d" | "r" | "m" if typmod == -1 && (collation == Oid::INVALID || collation == row.typcollation) => {
                    // A domain uses its underlying scalar order. A domain
                    // over a nested array has only a text image here.
                    if element.typtype == "d" {
                        let domain = self.resolve_type(row.typelem, -1, element.typcollation)?;
                        let base = domain.base_type();
                        if base.is_named_enum() {
                            SqlType::enum_array(oid, domain)
                        } else {
                            let storage = base.oid().array_type().unwrap_or(Oid::TEXT_ARRAY);
                            SqlType::named_array(oid, row.typelem, Some(storage))
                        }
                    } else if matches!(element.typtype.as_str(), "r" | "m") {
                        SqlType::named_array(oid, row.typelem, Some(Oid::TEXT_ARRAY))
                    } else {
                        SqlType::record_array(oid, row.typelem)
                    }
                }
                "c" | "d" | "e" | "r" | "m" => return Err(Error::InvalidCatalog),
                _ => SqlType::opaque(oid, typmod, collation),
            }
        } else if matches!(row.typtype.as_str(), "r" | "m") {
            let owner = if row.typtype == "m" {
                Some(self.multirange_owner(oid)?.ok_or(Error::InvalidCatalog)?)
            } else { None };
            let subtype = self.reader.require::<RangeDefinition>(owner.unwrap_or(oid))?.rngsubtype;
            SqlType::resolved_range(oid, subtype, self.range_order(subtype, &mut Vec::new())?, owner)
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

    // Sort and spill comparisons have no session. Bind the layout once,
    // without retaining the catalog reader or changing the declared OID.
    fn range_order(self, oid: Oid, path: &mut Vec<Oid>) -> Result<RangeOrder> {
        if oid.is_builtin() {
            return Ok(oid.into());
        }
        let row = self.reader.require::<TypeDefinition>(oid)?;
        if row.typtype == "d" {
            let chain = self.reader.domain_chain(row)?;
            let base = chain.last().ok_or(Error::InvalidCatalog)?.typbasetype;
            return self.range_order(base, path);
        }
        if row.typtype != "c" {
            let base = if row.is_base_definition() && row.typisdefined == 1 {
                self.reader.base_storage(&row)?
            } else { oid };
            return Ok(base.into());
        }
        if path.contains(&oid) {
            return Err(Error::InvalidCatalog);
        }
        path.push(oid);
        let fields = self.reader.attributes(row.typrelid)?.into_iter()
            .filter(|a| a.attisdropped == 0)
            .map(|a| self.range_order(a.atttypid, path))
            .collect::<Result<Vec<_>>>()?;
        path.pop();
        Ok(RangeOrder::Record(fields.into()))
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
            || self.typdelim.len() != 1
            || !matches!(self.typispreferred, 0 | 1)
            || !matches!(self.typlen, -2 | -1 | 1..=32767)
            || (self.typtype == "c") != (self.typrelid != Oid::INVALID)
        {
            return Err(Error::InvalidCatalog);
        }
        if let Some(ty) = self.oid.as_builtin() {
            if self.typnamespace != PG_CATALOG
                || self.typname != ty.name()
                || self.typtype != ty.type_kind()
                || self.typlen != i64::from(ty.len_bytes())
                || self.typcollation != ty.default_collation()
                || !self.typdelim.starts_with(ty.typdelim())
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
        } else if self.oid < Oid(FIRST) {
            let mut expected = crate::bootstrap::information_types()
                .find(|row| row.oid == self.oid).ok_or(Error::InvalidCatalog)?;
            expected.typacl.clone_from(&self.typacl);
            if expected != *self {
                return Err(Error::InvalidCatalog);
            }
        } else {
            if !matches!(self.typtype.as_str(), "b" | "e" | "d" | "r" | "m" | "p")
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
            SqlType::ordered_enum(oid, members.into_iter().map(|m| (m.oid, m.enumlabel, m._created as u64)))
                .ok_or(Error::InvalidCatalog)
        };
        let Some(cache) = self.cache else {
            return load();
        };
        let tablet = EnumMember::DEF.secondary(self.db, EnumMember::ORDER_INDEX)?;
        cache.load(self.snapshot, tablet, &i64::from(oid).to_be_bytes(), load)
    }
}
