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

//! The query codec stores the catalog identity and use-site modifiers directly. Payloads
//! are borrowed during encoding. Decoding validates the combination before
//! allocating a shared definition. Inline bits and pointers never cross this boundary.

use super::{info, EnumMembers, LobSize, SqlType, Oid, Repr, TypeInfo};
use serde::{Deserialize, Serialize};
use std::fmt;

// Arrays and domains over arrays share one non-recursive element descriptor.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum EnumElement<Members> {
    // Ordinary enum arrays have a single type identity in Q9.
    Plain(Oid, Members),
    Domain { declared: Oid, base: Oid, members: Members },
}

impl EnumElement<EnumMembers> {
    fn array(self, oid: Oid) -> Option<SqlType> {
        let (declared, base, members) = match self {
            Self::Plain(oid, members) => (oid, oid, members),
            Self::Domain { declared, base, members } => (declared, base, members),
        };
        if !info::user_defined(base) { return None; }
        let mut ty = SqlType::shared(TypeInfo::NamedEnum { oid: base, members });
        if declared != base {
            ty = SqlType::domain(declared, ty)?;
        }
        SqlType::enum_array(oid, ty)
    }
}

// Domains have one concrete base. Keep it non-recursive on disk too.
#[derive(Debug, Serialize, Deserialize)]
enum DomainBase<Members> {
    Builtin(Oid, i32),
    Composite(Oid),
    RecordArray(Oid, Oid, Option<Oid>),
    Opaque(Oid, i32),
    NamedEnum(Oid, Members),
    EnumArray(Oid, EnumElement<Members>),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredType<Members> {
    oid: Oid,
    typmod: i32,
    collation: Oid,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lob_size: Option<LobSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    members: Option<Members>,
    #[serde(skip_serializing_if = "Option::is_none")]
    opaque: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    composite: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<Vec<(String, SqlType)>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    range_subtype: Option<Oid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multirange_owner: Option<Oid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    record_element: Option<(Oid, Option<Oid>)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    domain_base: Option<DomainBase<Members>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enum_element: Option<EnumElement<Members>>,
}

impl SqlType {
    fn stored_enum_element(&self) -> Option<EnumElement<&EnumMembers>> {
        let element = self.enum_element()?;
        let base = element.base_type();
        let members = base.enum_members()?;
        Some(if element.is_domain() {
            EnumElement::Domain { declared: element.oid(), base: base.oid(), members }
        } else {
            EnumElement::Plain(base.oid(), members)
        })
    }

    fn stored(&self) -> StoredType<&EnumMembers> {
        StoredType {
            oid: self.oid(),
            typmod: self.typmod(),
            collation: self.collation_oid(),
            width: self.0.width(),
            lob_size: self.lob_size(),
            members: self.enum_members(),
            enum_element: self.stored_enum_element(),
            composite: self.is_composite().then_some(true),
            fields: self.record_fields().map(<[_]>::to_vec),
            range_subtype: self.range_subtype().filter(|_| self.builtin().is_none()),
            multirange_owner: self.multirange_owner().filter(|_| self.builtin().is_none()),
            record_element: self.record_element().map(|element| (element, self.domain_array_storage())),
            domain_base: self.is_domain().then(|| {
                let base = self.base_type();
                if let Some(members) = base.enum_members() {
                    DomainBase::NamedEnum(base.oid(), members)
                } else if let Some(element) = base.stored_enum_element() {
                    DomainBase::EnumArray(base.oid(), element)
                } else if base.is_composite() {
                    DomainBase::Composite(base.oid())
                } else if let Some(element) = base.record_element() {
                    DomainBase::RecordArray(base.oid(), element, base.domain_array_storage())
                } else if matches!(base.type_info(), Some(TypeInfo::Opaque { .. })) {
                    DomainBase::Opaque(base.oid(), base.typmod())
                } else {
                    DomainBase::Builtin(base.oid(), base.typmod())
                }
            }),
            opaque: matches!(self.type_info(), Some(TypeInfo::Opaque { .. })).then_some(true),
        }
    }
}

impl Serialize for SqlType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.stored().serialize(serializer)
    }
}

impl fmt::Debug for SqlType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.stored().fmt(f)
    }
}

impl StoredType<EnumMembers> {
    fn resolve(self) -> Option<SqlType> {
        let Self {
            oid,
            typmod,
            collation,
            width,
            lob_size,
            members,
            opaque,
            composite,
            record_element,
            range_subtype,
            multirange_owner,
            fields,
            domain_base,
            enum_element,
        } = self;
        if multirange_owner.is_some() && range_subtype.is_none() { return None; }
        if let Some(element) = enum_element {
            if typmod != -1 || collation != Oid::INVALID || fields.is_some()
                || width.is_some() || lob_size.is_some() || members.is_some() || opaque.is_some()
                || composite.is_some() || record_element.is_some() || range_subtype.is_some()
                || domain_base.is_some() {
                return None;
            }
            return element.array(oid);
        }
        if let Some(fields) = fields {
            if fields.is_empty() || oid != Oid::RECORD || typmod != -1 || collation != Oid::INVALID
                || width.is_some() || lob_size.is_some() || members.is_some()
                || opaque.is_some() || composite.is_some() || domain_base.is_some()
                || range_subtype.is_some() || record_element.is_some()
            {
                return None;
            }
            return SqlType::anonymous_record(fields);
        }
        if composite.is_some() || record_element.is_some() || range_subtype.is_some() {
            if !matches!((composite, record_element, range_subtype),
                (Some(true), None, None) | (None, Some(_), None) | (None, None, Some(_)))
                || typmod != -1
                || collation != Oid::INVALID
                || domain_base.is_some()
                || members.is_some()
                || opaque.is_some()
                || width.is_some()
                || lob_size.is_some()
            {
                return None;
            }
            if let Some(subtype) = range_subtype {
                return SqlType::resolved_range(oid, subtype, subtype.into(), multirange_owner);
            }
            return match record_element {
                Some((element, array)) => SqlType::named_array(oid, element, array),
                None => SqlType::composite(oid),
            };
        }
        if let Some(base) = domain_base {
            if typmod != -1 || members.is_some() || opaque.is_some() || width.is_some() || lob_size.is_some()
            {
                return None;
            }
            let base = match base {
                DomainBase::Builtin(id, modifier) => SqlType::from_catalog(id, modifier, collation)?,
                DomainBase::Opaque(id, modifier) => SqlType::opaque(id, modifier, collation)?,
                DomainBase::NamedEnum(id, members) if info::user_defined(id) && collation == Oid::INVALID => {
                    SqlType::shared(TypeInfo::NamedEnum { oid: id, members })
                }
                DomainBase::EnumArray(id, element) if collation == Oid::INVALID => element.array(id)?,
                DomainBase::Composite(id) if collation == Oid::INVALID => SqlType::composite(id)?,
                DomainBase::RecordArray(id, elem, array) if collation == Oid::INVALID => SqlType::named_array(id, elem, array)?,
                _ => return None,
            };
            return SqlType::domain(oid, base);
        }
        if oid == Oid::RECORD {
            return None;
        }
        let plain = typmod == -1 && collation == Oid::INVALID;
        match (members, opaque, width, lob_size) {
            (None, None, None, None) => {
                if oid == Oid::INVALID && plain {
                    Some(SqlType::NULL)
                } else {
                    SqlType::from_catalog(oid, typmod, collation)
                }
            }
            (Some(members), None, None, None) if info::user_defined(oid) && plain => {
                Some(SqlType::shared(TypeInfo::NamedEnum { oid, members }))
            }
            (None, Some(true), None, None) => SqlType::opaque(oid, typmod, collation),
            (None, None, Some(width), None) if typmod == -1 => {
                SqlType::from_catalog(oid, typmod, collation)?;
                match oid {
                    Oid::BYTEA => Some(SqlType::varbinary(width)),
                    Oid::VARCHAR | Oid::BPCHAR if oid.declared(width).is_none() => {
                        Some(SqlType(Repr::bounded(oid, collation, width)))
                    }
                    _ => None,
                }
            }
            (None, None, None, Some(size))
                if typmod == -1 && matches!(oid, Oid::TEXT | Oid::BYTEA) =>
            {
                SqlType::from_catalog(oid, typmod, collation)?;
                Some(SqlType(Repr::lob(oid, collation, size)))
            }
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for SqlType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredType::deserialize(deserializer)?
            .resolve()
            .ok_or_else(|| serde::de::Error::custom("invalid stored SQL type"))
    }
}
