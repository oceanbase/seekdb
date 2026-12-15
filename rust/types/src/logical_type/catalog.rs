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

use super::{LogicalType, Repr, TypeInfo, ValueKind};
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
        let spec = Self::decode(typmod);
        match spec.typmod() {
            Some(encoded) if encoded == typmod => Some(spec),
            _ => None,
        }
    }

    // A declaration already validated its typmod when it was constructed.
    const fn decode(typmod: i32) -> Self {
        let packed = typmod - VAR_HEADER;
        Self {
            precision: (packed >> 16) as u16,
            // Sign-extend the 11-bit scale.
            scale: (((packed & 0x7ff) ^ 0x400) - 0x400) as i16,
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
        Self(Repr::builtin(builtin))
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
        Some(Self(Repr::catalog(builtin, typmod, collation)))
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
        if matches!(
            self.native_kind(),
            Some(ValueKind::Char | ValueKind::Varchar)
        ) {
            return Some(self.0.data());
        }
        match self.builtin() {
            Some(Builtin::Varchar | Builtin::Bpchar) if self.0.typmod() > VAR_HEADER => {
                Some((self.0.typmod() - VAR_HEADER) as u32)
            }
            _ => None,
        }
    }

    pub fn numeric(precision: u16, scale: i16) -> Option<Self> {
        let typmod = NumericSpec { precision, scale }.typmod()?;
        Some(Self(Repr::catalog(Builtin::Numeric, typmod, Oid::INVALID)))
    }

    pub const fn numeric_spec(&self) -> Option<NumericSpec> {
        if self.0.is_modified() && matches!(self.0.inline_kind(), ValueKind::Decimal) {
            Some(NumericSpec::decode(self.0.typmod()))
        } else {
            None
        }
    }

    pub const fn is_dynamic_numeric(&self) -> bool {
        matches!(self.0.builtin_oid(), Some(oid) if oid.0 == Builtin::Numeric as u32 && !self.0.is_modified())
    }

    /// Native narrow integers and bounded binary/LOB declarations retain
    /// their own constraints even when using a wider catalog signature.
    pub const fn builtin(&self) -> Option<Builtin> {
        if let Some(oid) = self.0.builtin_oid() {
            return Builtin::from_oid(oid);
        }
        use ValueKind::*;
        match self.native_kind() {
            Some(I8) => Some(Builtin::Int2),
            Some(I24) => Some(Builtin::Int4),
            Some(Varbinary | TinyBlob | Blob | MediumBlob | LongBlob) => Some(Builtin::Bytea),
            Some(TinyText | Text | MediumText | LongText) => Some(Builtin::Text),
            _ => None,
        }
    }

    #[inline]
    pub fn oid(&self) -> Oid {
        if let Some(oid) = self.0.builtin_oid() {
            return oid;
        }
        match self.type_info() {
            Some(TypeInfo::NamedEnum { oid, .. } | TypeInfo::Opaque { oid, .. }) => *oid,
            Some(TypeInfo::Record { .. }) => Oid::RECORD,
            None => self.builtin().map_or(Oid::INVALID, Builtin::oid),
        }
    }

    #[inline]
    pub fn typmod(&self) -> i32 {
        match self.type_info() {
            Some(TypeInfo::Opaque { typmod, .. }) => *typmod,
            _ => self.0.typmod(),
        }
    }

    #[inline]
    pub fn collation_oid(&self) -> Oid {
        if let Some(kind) = self.native_kind() {
            return match kind {
                ValueKind::Varchar | ValueKind::Char => Oid::C_COLLATION,
                tier if tier.is_text_lob() => Oid(self.0.data()),
                _ => Oid::INVALID,
            };
        }
        if self.0.is_modified() {
            return self.0.modified_collation();
        }
        if let Some(builtin) = self.builtin() {
            return builtin.default_collation();
        }
        match self.type_info() {
            Some(TypeInfo::Opaque { collation, .. }) => *collation,
            _ if self.labels().is_some() => Oid::C_COLLATION,
            _ => Oid::INVALID,
        }
    }

    pub fn without_typmod(&self) -> Self {
        if self.0.is_modified() {
            let builtin = self.builtin().expect("modified builtin");
            Self(Repr::catalog(builtin, -1, self.0.modified_collation()))
        } else {
            self.clone()
        }
    }

    pub fn with_collation_oid(&self, collation: Oid) -> Option<Self> {
        if let Some(tier) = self.native_kind().filter(|k| k.is_text_lob()) {
            return Self::text_with_collation(tier, collation);
        }
        let builtin = self.builtin()?;
        if builtin.default_collation() == Oid::INVALID {
            return None;
        }
        Self::from_catalog(builtin.oid(), self.typmod(), collation)
    }
}
