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

use super::{info, EnumMembers, LobSize, LogicalType, Oid, RecordField, Repr, TypeInfo};
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredType<Fields, Members> {
    oid: Oid,
    typmod: i32,
    collation: Oid,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lob_size: Option<LobSize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<Fields>,
    #[serde(skip_serializing_if = "Option::is_none")]
    members: Option<Members>,
    #[serde(skip_serializing_if = "Option::is_none")]
    opaque: Option<bool>,
}

impl LogicalType {
    fn stored(&self) -> StoredType<&[RecordField], &EnumMembers> {
        StoredType {
            oid: self.oid(),
            typmod: self.typmod(),
            collation: self.collation_oid(),
            width: self.0.width(),
            lob_size: self.lob_size(),
            fields: self.fields(),
            members: self.enum_members(),
            opaque: matches!(self.type_info(), Some(TypeInfo::Opaque { .. })).then_some(true),
        }
    }
}

impl Serialize for LogicalType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.stored().serialize(serializer)
    }
}

impl fmt::Debug for LogicalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.stored().fmt(f)
    }
}

impl StoredType<Box<[RecordField]>, EnumMembers> {
    fn resolve(self) -> Option<LogicalType> {
        let Self {
            oid,
            typmod,
            collation,
            width,
            lob_size,
            fields,
            members,
            opaque,
        } = self;
        let plain = typmod == -1 && collation == Oid::INVALID;
        match (fields, members, opaque, width, lob_size) {
            (None, None, None, None, None) => {
                if oid == Oid::INVALID && plain {
                    Some(LogicalType::NULL)
                } else {
                    LogicalType::from_catalog(oid, typmod, collation)
                }
            }
            (Some(fields), None, None, None, None) if oid == Oid::RECORD && plain => {
                Some(LogicalType::shared(TypeInfo::Record { fields }))
            }
            (None, Some(members), None, None, None) if info::user_defined(oid) && plain => {
                Some(LogicalType::shared(TypeInfo::NamedEnum { oid, members }))
            }
            (None, None, Some(true), None, None) => LogicalType::opaque(oid, typmod, collation),
            (None, None, None, Some(width), None) if typmod == -1 => {
                LogicalType::from_catalog(oid, typmod, collation)?;
                match oid {
                    Oid::BYTEA => Some(LogicalType::varbinary(width)),
                    Oid::VARCHAR | Oid::BPCHAR if oid.declared(width).is_none() => {
                        Some(LogicalType(Repr::bounded(oid, collation, width)))
                    }
                    _ => None,
                }
            }
            (None, None, None, None, Some(size))
                if typmod == -1 && matches!(oid, Oid::TEXT | Oid::BYTEA) =>
            {
                LogicalType::from_catalog(oid, typmod, collation)?;
                Some(LogicalType(Repr::lob(oid, collation, size)))
            }
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for LogicalType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredType::deserialize(deserializer)?
            .resolve()
            .ok_or_else(|| serde::de::Error::custom("invalid stored SQL type"))
    }
}
