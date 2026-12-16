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

//! Q4 stores the catalog identity and use-site modifiers directly. Payloads
//! are borrowed during encoding. Decoding validates the combination before
//! allocating a shared definition. Inline bits and pointers never cross this boundary.

use super::{info, EnumMembers, LobSize, SqlType, Oid, Repr, TypeInfo};
use serde::{Deserialize, Serialize};
use std::fmt;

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
    domain_base: Option<(Oid, i32)>,
}

impl SqlType {
    fn stored(&self) -> StoredType<&EnumMembers> {
        StoredType {
            oid: self.oid(),
            typmod: self.typmod(),
            collation: self.collation_oid(),
            width: self.0.width(),
            lob_size: self.lob_size(),
            members: self.enum_members(),
            composite: self.is_composite().then_some(true),
            domain_base: self.is_domain().then(|| (self.base_type().oid(), self.base_type().typmod())),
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
            domain_base,
        } = self;
        if let Some(composite) = composite {
            if !composite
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
            return SqlType::composite(oid);
        }
        if let Some((base, modifier)) = domain_base {
            if typmod != -1 || members.is_some() || opaque.is_some() || width.is_some() || lob_size.is_some()
            {
                return None;
            }
            return SqlType::domain(oid, SqlType::from_catalog(base, modifier, collation)?);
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
