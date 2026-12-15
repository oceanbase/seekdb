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

//! Stable Q3 declarations. Deserialization checks all catalog and native
//! parameters through the same constructors as the binder.

use super::{
    Builtin, FloatSpec, LabelDomain, LogicalType, Oid, Repr, TextCollation, TypeInfo, ValueKind,
};
use std::fmt;

#[derive(Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename = "TypeRepr")]
pub(super) enum Declaration {
    Builtin {
        #[serde(rename = "oid")]
        builtin: Builtin,
        typmod: i32,
        collation: Oid,
    },
    Shared(TypeInfo),

    // Native declarations without an exact built-in equivalent.
    Null,
    I8,
    I24,
    U8,
    U16,
    U24,
    U32,
    U64,
    Bit {
        width: u8,
    },
    F32(FloatSpec),
    F64(FloatSpec),
    UnsignedF32(FloatSpec),
    UnsignedF64(FloatSpec),
    Date,
    DateTime {
        precision: u8,
    },
    Time {
        precision: u8,
    },
    Timestamp {
        precision: u8,
    },
    Year,
    Char {
        max_chars: u32,
        collation: TextCollation,
    },
    Varchar {
        max_chars: u32,
        collation: TextCollation,
    },
    Binary {
        max_bytes: u32,
    },
    Varbinary {
        max_bytes: u32,
    },
    Text {
        tier: ValueKind,
        collation: Oid,
    },
    TinyBlob,
    Blob,
    MediumBlob,
    LongBlob,
    Json,
    Geometry,
    Enum(LabelDomain),
    Set(LabelDomain),
}

impl LogicalType {
    fn with_declaration<R>(&self, use_declaration: impl FnOnce(&Declaration) -> R) -> R {
        if let Some(shared) = self.0.definition() {
            return use_declaration(shared);
        }
        if let Some(oid) = self.0.builtin_oid() {
            let builtin = Builtin::from_oid(oid).expect("valid packed builtin");
            return use_declaration(&Declaration::Builtin {
                builtin,
                typmod: self.0.typmod(),
                collation: self.collation_oid(),
            });
        }
        use Declaration as D;
        use ValueKind::*;
        let data = self.0.data();
        use_declaration(&match self.0.inline_kind() {
            Null => D::Null,
            I8 => D::I8,
            I24 => D::I24,
            U8 => D::U8,
            U16 => D::U16,
            U24 => D::U24,
            U32 => D::U32,
            U64 => D::U64,
            Bit => D::Bit { width: data as u8 },
            F32 => D::F32(FloatSpec::decode(data)),
            F64 => D::F64(FloatSpec::decode(data)),
            UnsignedF32 => D::UnsignedF32(FloatSpec::decode(data)),
            UnsignedF64 => D::UnsignedF64(FloatSpec::decode(data)),
            Date => D::Date,
            DateTime => D::DateTime {
                precision: data as u8,
            },
            Time => D::Time {
                precision: data as u8,
            },
            Timestamp => D::Timestamp {
                precision: data as u8,
            },
            Year => D::Year,
            Char => D::Char {
                max_chars: data,
                collation: TextCollation::C,
            },
            Varchar => D::Varchar {
                max_chars: data,
                collation: TextCollation::C,
            },
            Binary => D::Binary { max_bytes: data },
            Varbinary => D::Varbinary { max_bytes: data },
            tier @ (TinyText | Text | MediumText | LongText) => D::Text {
                tier,
                collation: Oid(data),
            },
            TinyBlob => D::TinyBlob,
            Blob => D::Blob,
            MediumBlob => D::MediumBlob,
            LongBlob => D::LongBlob,
            Json => D::Json,
            Geometry => D::Geometry,
            I16 | I32 | I64 | Decimal | Enum | Set | NamedEnum | Record | Opaque => {
                unreachable!("non-native declaration")
            }
        })
    }
}

impl serde::Serialize for LogicalType {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.with_declaration(|declaration| {
            serializer.serialize_newtype_struct("LogicalType", declaration)
        })
    }
}

impl fmt::Debug for LogicalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.with_declaration(|declaration| {
            f.debug_tuple("LogicalType").field(declaration).finish()
        })
    }
}

fn floating(kind: ValueKind, spec: FloatSpec) -> Option<LogicalType> {
    match spec {
        FloatSpec::Fixed { digits, scale } => {
            LogicalType::declare_floating(kind, digits.into(), Some(scale.into())).ok()
        }
        FloatSpec::Computed { scale } if scale > LogicalType::MAX_FLOATING_SCALE => None,
        _ => LogicalType::floating(kind, spec),
    }
}

impl TryFrom<Declaration> for LogicalType {
    type Error = &'static str;

    fn try_from(declaration: Declaration) -> Result<Self, Self::Error> {
        use Declaration::*;
        match declaration {
            Builtin {
                builtin,
                typmod,
                collation,
            } => Self::from_catalog(builtin.oid(), typmod, collation),
            Shared(ref info) if info.valid() => Some(Self(Repr::shared(declaration))),
            Enum(ref domain) if domain.valid(u16::MAX as usize) => {
                Some(Self(Repr::shared(declaration)))
            }
            Set(ref domain) if domain.valid(u64::BITS as usize) => {
                Some(Self(Repr::shared(declaration)))
            }
            Shared(_) | Enum(_) | Set(_) => None,
            Null => Some(Self::NULL),
            I8 => Some(Self::I8),
            I24 => Some(Self::I24),
            U8 => Some(Self::U8),
            U16 => Some(Self::U16),
            U24 => Some(Self::U24),
            U32 => Some(Self::U32),
            U64 => Some(Self::U64),
            Bit { width } => Self::bit(width),
            F32(spec) => floating(ValueKind::F32, spec),
            F64(spec) => floating(ValueKind::F64, spec),
            UnsignedF32(spec) => floating(ValueKind::UnsignedF32, spec),
            UnsignedF64(spec) => floating(ValueKind::UnsignedF64, spec),
            Date => Some(Self::DATE),
            DateTime { precision } => Self::datetime(precision.into()),
            Timestamp { precision } => Self::timestamp(precision.into()),
            Time { precision } => Self::time(precision.into()),
            Year => Some(Self::YEAR),
            Char {
                max_chars,
                collation,
            } => Some(Self::char(max_chars, collation)),
            Varchar {
                max_chars,
                collation,
            } => Some(Self::varchar(max_chars, collation)),
            Binary { max_bytes } => Some(Self::binary(max_bytes)),
            Varbinary { max_bytes } => Some(Self::varbinary(max_bytes)),
            Text { tier, collation } => Self::text_with_collation(tier, collation),
            TinyBlob => Self::blob(ValueKind::TinyBlob),
            Blob => Self::blob(ValueKind::Blob),
            MediumBlob => Self::blob(ValueKind::MediumBlob),
            LongBlob => Self::blob(ValueKind::LongBlob),
            Json => Some(Self::JSON),
            Geometry => Some(Self::GEOMETRY),
        }
        .ok_or("invalid SQL type declaration")
    }
}
