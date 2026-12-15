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

//! Use-site modifiers. Only this module knows how a catalog typmod is packed.

use super::{LogicalType, TypeInfo, TypeRepr, ValueKind};
use crate::{Builtin, Oid};
use charset::TextCollation;

const VAR_HEADER: i32 = 4;
const MAX_CHARACTERS: i32 = 10_485_760;

/// PostgreSQL NUMERIC accepts negative scales and scales greater than precision.
/// This declaration range is wider than the current arithmetic implementation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NumericSpec {
    pub precision: u16,
    pub scale: i16,
}

impl NumericSpec {
    pub const fn typmod(self) -> Option<i32> {
        if self.precision == 0 || self.precision > 1000 || self.scale < -1000 || self.scale > 1000 {
            return None;
        }
        Some((((self.precision as i32) << 16) | (self.scale as i32 & 0x7ff)) + VAR_HEADER)
    }

    pub const fn from_typmod(typmod: i32) -> Option<Self> {
        if typmod < VAR_HEADER {
            return None;
        }
        let packed = typmod - VAR_HEADER;
        let spec = Self {
            precision: (packed >> 16) as u16,
            // Sign-extend the 11-bit scale. Re-encoding also checks reserved bits.
            scale: (((packed & 0x7ff) ^ 0x400) - 0x400) as i16,
        };
        match spec.typmod() {
            Some(encoded) if encoded == typmod => Some(spec),
            _ => None,
        }
    }
}

impl Builtin {
    pub fn declared(self, size: u32) -> Option<LogicalType> {
        if matches!(self, Self::Varchar | Self::Bpchar) {
            let typmod = i32::try_from(size).ok()?.checked_add(VAR_HEADER)?;
            LogicalType::from_catalog(self.oid(), typmod, self.default_collation())
        } else {
            Some(self.logical_type())
        }
    }

    /// Select a kernel family independently of the type's catalog identity.
    pub(super) const fn kind(self) -> ValueKind {
        use Builtin::*;
        match self {
            Bool => ValueKind::I8,
            Int2 => ValueKind::I16,
            Int4 => ValueKind::I32,
            Int8 | Oid | Regproc | Regtype => ValueKind::I64,
            Float4 => ValueKind::F32,
            Float8 => ValueKind::F64,
            Numeric => ValueKind::Decimal,
            Bytea => ValueKind::Varbinary,
            Bpchar => ValueKind::Char,
            Text | Name | Varchar | Char | Any | Unknown | PgNodeTree | Int2Vector | OidVector
            | Int4Array => ValueKind::Varchar,
        }
    }
}

impl LogicalType {
    pub(crate) const fn unmodified(builtin: Builtin) -> Self {
        Self(TypeRepr::Builtin {
            builtin,
            typmod: -1,
            collation: builtin.default_collation(),
        })
    }

    /// Rebuild a known builtin exactly as declared. Non-builtin OIDs require
    /// catalog resolution, including the field list for an anonymous record.
    pub fn from_catalog(oid: Oid, typmod: i32, collation: Oid) -> Option<Self> {
        let builtin = Builtin::from_oid(oid)?;
        let valid = match builtin {
            Builtin::Numeric => typmod == -1 || NumericSpec::from_typmod(typmod).is_some(),
            Builtin::Varchar | Builtin::Bpchar => {
                typmod == -1 || (VAR_HEADER + 1..=VAR_HEADER + MAX_CHARACTERS).contains(&typmod)
            }
            _ => typmod == -1,
        };
        if !valid
            || collation != Oid::INVALID
                && (builtin.default_collation() == Oid::INVALID
                    || !matches!(collation, Oid::DEFAULT_COLLATION | Oid::C_COLLATION))
        {
            return None;
        }
        Some(Self(TypeRepr::Builtin {
            builtin,
            typmod,
            collation,
        }))
    }

    pub(super) fn character(
        builtin: Builtin,
        length: u32,
        collation: TextCollation,
    ) -> Option<Self> {
        let oid = match collation {
            TextCollation::C => Oid::C_COLLATION,
        };
        Self::from_catalog(
            builtin.oid(),
            i32::try_from(length).ok()?.checked_add(VAR_HEADER)?,
            oid,
        )
    }

    #[inline]
    pub const fn max_chars(&self) -> Option<u32> {
        match &self.0 {
            TypeRepr::Builtin {
                builtin: Builtin::Varchar | Builtin::Bpchar,
                typmod,
                ..
            } if *typmod > VAR_HEADER => Some((*typmod - VAR_HEADER) as u32),
            TypeRepr::Char { max_chars, .. } | TypeRepr::Varchar { max_chars, .. } => {
                Some(*max_chars)
            }
            _ => None,
        }
    }

    pub fn numeric(precision: u16, scale: i16) -> Option<Self> {
        let typmod = NumericSpec { precision, scale }.typmod()?;
        Some(Self(TypeRepr::Builtin {
            builtin: Builtin::Numeric,
            typmod,
            collation: Oid::INVALID,
        }))
    }

    pub const fn numeric_spec(&self) -> Option<NumericSpec> {
        match &self.0 {
            TypeRepr::Builtin {
                builtin: Builtin::Numeric,
                typmod,
                ..
            } => NumericSpec::from_typmod(*typmod),
            _ => None,
        }
    }

    pub const fn is_dynamic_numeric(&self) -> bool {
        matches!(
            self.0,
            TypeRepr::Builtin {
                builtin: Builtin::Numeric,
                typmod: -1,
                ..
            }
        )
    }

    /// Native narrow integers and bounded binary/LOB declarations retain
    /// their own constraints even when using a wider catalog signature.
    pub const fn builtin(&self) -> Option<Builtin> {
        use TypeRepr as R;
        Some(match &self.0 {
            R::Builtin { builtin, .. } => *builtin,
            R::I8 => Builtin::Int2,
            R::I24 => Builtin::Int4,
            R::Varbinary { .. } | R::TinyBlob | R::Blob | R::MediumBlob | R::LongBlob => {
                Builtin::Bytea
            }
            R::Text { .. } => Builtin::Text,
            _ => return None,
        })
    }

    pub fn oid(&self) -> Oid {
        match self.type_info() {
            Some(TypeInfo::NamedEnum { oid, .. } | TypeInfo::Opaque { oid, .. }) => *oid,
            Some(TypeInfo::Record { .. }) => Oid::RECORD,
            None => self.builtin().map_or(Oid::INVALID, Builtin::oid),
        }
    }

    pub fn typmod(&self) -> i32 {
        match &self.0 {
            TypeRepr::Builtin { typmod, .. } => *typmod,
            _ => match self.type_info() {
                Some(TypeInfo::Opaque { typmod, .. }) => *typmod,
                _ => -1,
            },
        }
    }

    pub fn collation_oid(&self) -> Oid {
        match &self.0 {
            TypeRepr::Builtin { collation, .. } | TypeRepr::Text { collation, .. } => *collation,
            _ => match self.type_info() {
                Some(TypeInfo::Opaque { collation, .. }) => *collation,
                _ if self.collation().is_some() => Oid::C_COLLATION,
                _ => Oid::INVALID,
            },
        }
    }

    pub fn without_typmod(&self) -> Self {
        match &self.0 {
            TypeRepr::Builtin {
                builtin, collation, ..
            } => Self(TypeRepr::Builtin {
                builtin: *builtin,
                collation: *collation,
                typmod: -1,
            }),
            _ => self.clone(),
        }
    }

    pub fn with_collation_oid(&self, collation: Oid) -> Option<Self> {
        if let TypeRepr::Text { tier, .. } = &self.0 {
            return Self::text_with_collation(*tier, collation);
        }
        let builtin = self.builtin()?;
        if builtin.default_collation() == Oid::INVALID {
            return None;
        }
        Self::from_catalog(builtin.oid(), self.typmod(), collation)
    }
}
