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

use super::{SqlType, Repr, TypeInfo};
use crate::Oid;
use charset::TextCollation;

const VAR_HEADER: i32 = 4;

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

impl Oid {
    /// Arrays carry the element's type modifier, just as pg_attribute does.
    pub fn accepts_time_precision(self) -> bool {
        matches!(self.array_element().unwrap_or(self),
            Self::TIME | Self::TIME_WITH_TIME_ZONE | Self::TIMESTAMP | Self::TIMESTAMPTZ)
    }

    pub fn declared(self, size: u32) -> Option<SqlType> {
        if self == Self::INTERVAL {
            let n = i32::try_from(size).ok()?;
            let modifier = if n <= 6 { crate::postgres::interval::Range::Full.typmod(Some(n))? } else { n };
            return SqlType::from_catalog(self, modifier, self.default_collation());
        }
        if self.accepts_time_precision() && size <= 6 {
            SqlType::from_catalog(self, size as i32, Oid::INVALID)
        } else if matches!(self, Self::BIT | Self::VARBIT | Self::BIT_ARRAY | Self::VARBIT_ARRAY) {
            SqlType::from_catalog(self, size.try_into().ok()?, Oid::INVALID)
        } else if matches!(self, Self::VARCHAR | Self::BPCHAR | Self::VARCHAR_ARRAY | Self::BPCHAR_ARRAY) {
            let typmod = i32::try_from(size).ok()?.checked_add(VAR_HEADER)?;
            SqlType::from_catalog(self, typmod, self.default_collation())
        } else {
            self.as_builtin().map(Self::sql_type)
        }
    }
}

impl SqlType {
    pub const MAX_CHARACTERS: i32 = 10_485_760;
    pub const MAX_BITS: i32 = 8 * Self::MAX_CHARACTERS;

    pub(crate) const fn unmodified(builtin: Oid) -> Self {
        Self(Repr::catalog(builtin, -1, builtin.default_collation()))
    }

    /// Rebuild a known builtin exactly as declared. Non-builtin OIDs require
    /// catalog resolution.
    pub fn from_catalog(oid: Oid, typmod: i32, collation: Oid) -> Option<Self> {
        let valid = match oid {
            Oid::INTERVAL => crate::postgres::interval::Range::decode(typmod).is_some(),
            _ if oid.accepts_time_precision() => (-1..=6).contains(&typmod),
            Oid::BIT | Oid::VARBIT | Oid::BIT_ARRAY | Oid::VARBIT_ARRAY => typmod == -1 || (1..=Self::MAX_BITS).contains(&typmod),
            Oid::NUMERIC | Oid::NUMERIC_ARRAY => typmod == -1 || NumericSpec::from_typmod(typmod).is_some(),
            Oid::VARCHAR | Oid::BPCHAR | Oid::VARCHAR_ARRAY | Oid::BPCHAR_ARRAY => {
                typmod == -1 || (VAR_HEADER + 1..=VAR_HEADER + Self::MAX_CHARACTERS).contains(&typmod)
            }
            _ => oid.is_builtin() && typmod == -1,
        };
        if !valid
            || collation != Oid::INVALID
                && (oid.default_collation() == Oid::INVALID
                    || !matches!(collation, Oid::DEFAULT_COLLATION | Oid::C_COLLATION | Oid::POSIX_COLLATION | Oid::UNICODE_FAST_COLLATION))
        {
            return None;
        }
        Some(Self(Repr::catalog(oid, typmod, collation)))
    }

    pub(super) fn character(oid: Oid, length: u32, collation: TextCollation) -> Self {
        let collation = match collation {
            TextCollation::C => Oid::C_COLLATION,
        };
        if (1..=Self::MAX_CHARACTERS as u32).contains(&length) {
            Self(Repr::catalog(oid, length as i32 + VAR_HEADER, collation))
        } else {
            // An empty literal or an expression result may have a width
            // outside the range of a declared PostgreSQL column.
            Self(Repr::bounded(oid, collation, length))
        }
    }

    #[inline]
    pub const fn max_chars(&self) -> Option<u32> {
        match self.builtin() {
            Some(Oid::VARCHAR | Oid::BPCHAR) if self.0.typmod() > VAR_HEADER => {
                Some((self.0.typmod() - VAR_HEADER) as u32)
            }
            Some(Oid::VARCHAR | Oid::BPCHAR) => self.0.width(),
            _ => None,
        }
    }

    pub fn numeric(precision: u16, scale: i16) -> Option<Self> {
        let typmod = NumericSpec { precision, scale }.typmod()?;
        Some(Self(Repr::catalog(Oid::NUMERIC, typmod, Oid::INVALID)))
    }

    pub const fn numeric_spec(&self) -> Option<NumericSpec> {
        if self.0.typmod() != -1 && self.is_decimal() {
            Some(NumericSpec::decode(self.0.typmod()))
        } else {
            None
        }
    }

    pub const fn is_dynamic_numeric(&self) -> bool {
        self.is_decimal() && self.0.typmod() == -1
    }

    /// Only inline declarations have a built-in type OID.
    #[inline]
    pub const fn builtin(&self) -> Option<Oid> {
        match self.0.inline_oid() {
            Some(Oid::INVALID) => None,
            oid => oid,
        }
    }

    #[inline]
    pub fn oid(&self) -> Oid {
        match self.type_info() {
            Some(TypeInfo::AnonymousRecord(_)) => Oid::RECORD,
            Some(TypeInfo::Range { oid, .. } | TypeInfo::Composite { oid } | TypeInfo::RecordArray { oid, .. } | TypeInfo::EnumArray { oid, .. } | TypeInfo::Domain { oid, .. } | TypeInfo::NamedEnum { oid, .. } | TypeInfo::Opaque { oid, .. }) => *oid,
            None => self.0.inline_oid().expect("inline type"),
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
        match self.type_info() {
            Some(TypeInfo::Domain { base, .. }) => base.collation_oid(),
            Some(TypeInfo::Opaque { collation, .. }) => *collation,
            Some(_) => Oid::INVALID,
            None => self.0.collation(),
        }
    }

    pub fn widens_varchar(&self, prior: &Self) -> bool {
        self.builtin() == Some(Oid::VARCHAR)
            && prior.builtin() == self.builtin()
            && self.collation_oid() == prior.collation_oid()
            && prior.typmod() >= 4
            && (self.typmod() < 0 || self.typmod() > prior.typmod())
    }

    pub fn without_typmod(&self) -> Self {
        if self.0.typmod() != -1 {
            Self(Repr::catalog(self.oid(), -1, self.0.collation()))
        } else {
            self.clone()
        }
    }

    pub fn with_collation_oid(&self, collation: Oid) -> Option<Self> {
        let oid = self.builtin()?;
        if oid.default_collation() == Oid::INVALID {
            return None;
        }
        let resolved = Self::from_catalog(oid, self.typmod(), collation)?;
        Some(if let Some(size) = self.lob_size() {
            Self(Repr::lob(oid, collation, size))
        } else if let Some(width) = self.0.width() {
            Self(Repr::bounded(oid, collation, width))
        } else {
            resolved
        })
    }
}
