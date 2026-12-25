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

//! Owned SQL declarations. Catalog identity, use-site modifiers and collations
//! travel together. Only variable-sized definitions require shared storage.

use crate::{FloatingDeclarationError, IntegerWidth, LobSize, Oid};
use charset::TextCollation;

mod catalog;
mod info;
mod repr;
mod stored;
pub use catalog::NumericSpec;
pub use info::{EnumMembers, TypeInfo};
use repr::Repr;

/// A SQL declaration. Copies of variable-size definitions share ownership.
#[derive(Clone, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct SqlType(Repr);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecimalDeclarationError {
    ZeroPrecision,
    PrecisionTooLarge,
    ScaleTooLarge,
    ScaleExceedsPrecision,
}

impl SqlType {
    pub const MAX_DECIMAL_PRECISION: u8 = 65;
    pub const MAX_DECIMAL_SCALE: u8 = 30;

    /// Untyped NULL has no pg_type entry. Typed nulls carry their actual type.
    pub const NULL: Self = Self(Repr::catalog(Oid::INVALID, -1, Oid::INVALID));

    /// A routine may project a record whose layout is known only at runtime.
    pub fn supports_projection(&self) -> bool {
        self.oid() == Oid::RECORD || self.supports_value()
    }

    /// Check whether scalar execution supports this declaration.
    pub fn supports_value(&self) -> bool {
        self.is_null()
            || self.builtin().is_some_and(Oid::supports_value)
            || self.is_named_enum() || self.enum_element().is_some()
            || self.is_composite()
            || self.record_fields().is_some()
            || self.record_element().is_some() || self.range_subtype().is_some()
            || (self.is_domain() && self.base_type().supports_value())
    }

    /// Width and sign of the integer carrier used by scalar and column
    /// conversions. BOOL and OID aliases retain their own SQL domains.
    #[inline]
    pub const fn integer_width(&self) -> Option<IntegerWidth> {
        match self.builtin() {
            Some(Oid::BOOL) => Some(IntegerWidth::I8),
            Some(Oid::INT2) => Some(IntegerWidth::I16),
            Some(Oid::INT4) => Some(IntegerWidth::I32),
            Some(Oid::INT8 | Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY | Oid::REGTYPE | Oid::REGCLASS | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGCONFIG
                | Oid::XID | Oid::XID8 | Oid::OID8 | Oid::PG_LSN | Oid::CID | Oid::TID | Oid::MONEY | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) => Some(IntegerWidth::I64),
            _ => None,
        }
    }

    pub const fn integer(width: IntegerWidth) -> Option<Self> {
        match width {
            IntegerWidth::I16 => Some(Oid::INT2.sql_type()),
            IntegerWidth::I32 => Some(Oid::INT4.sql_type()),
            IntegerWidth::I64 => Some(Oid::INT8.sql_type()),
            _ => None,
        }
    }

    pub fn integer_bits(&self) -> Option<u8> {
        self.integer_width().map(IntegerWidth::bits)
    }

    /// Domain of the signed carrier used for integers, booleans and object IDs.
    #[inline]
    pub fn signed_bounds(&self) -> Option<(i64, i64)> {
        Some(match self.oid() {
            Oid::BOOL => (0, 1),
            Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR
            | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY
            | Oid::REGTYPE | Oid::REGCLASS | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGCONFIG | Oid::XID | Oid::CID => (0, u32::MAX.into()),
            Oid::INT2 => (i16::MIN.into(), i16::MAX.into()),
            Oid::INT4 => (i32::MIN.into(), i32::MAX.into()),
            Oid::INT8 | Oid::XID8 | Oid::OID8 | Oid::PG_LSN | Oid::TID | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::MONEY => (i64::MIN, i64::MAX),
            _ => return None,
        })
    }

    #[inline]
    pub fn accepts_signed(&self, value: i64) -> bool {
        self.signed_bounds().is_some_and(|(low, high)| (low..=high).contains(&value))
    }

    pub fn integer_bounds(&self) -> Option<(i128, i128)> {
        self.integer_width().map(IntegerWidth::bounds)
    }
    pub fn is_integer(&self) -> bool {
        self.integer_width().is_some()
    }
    pub fn is_signed_integer(&self) -> bool {
        self.integer_width()
            .is_some_and(IntegerWidth::is_signed_integer)
    }
    pub const fn is_decimal(&self) -> bool {
        matches!(self.builtin(), Some(Oid::NUMERIC))
    }
    pub fn is_numeric(&self) -> bool {
        self.is_integer() || self.is_decimal() || self.is_floating()
    }
    pub fn is_f32(&self) -> bool {
        self.oid() == Oid::FLOAT4
    }
    pub fn is_f64(&self) -> bool {
        self.oid() == Oid::FLOAT8
    }
    pub fn is_floating(&self) -> bool {
        matches!(self.oid(), Oid::FLOAT4 | Oid::FLOAT8)
    }
    pub fn is_named_enum(&self) -> bool {
        self.enum_members().is_some()
    }
    pub const fn is_null(&self) -> bool {
        matches!(self.0.inline_oid(), Some(Oid::INVALID))
    }

    pub fn is_char(&self) -> bool {
        self.oid() == Oid::BPCHAR
    }
    /// Variable character semantics include catalog types such as NAME.
    pub fn is_varchar(&self) -> bool {
        matches!(
            self.oid(),
            Oid::TEXT
                | Oid::NAME
                | Oid::VARCHAR
                | Oid::CHAR
                | Oid::ANY
                | Oid::ANYARRAY
                | Oid::UNKNOWN
                | Oid::PG_NODE_TREE
                | Oid::INT2_VECTOR
                | Oid::OID_VECTOR
                | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::TID_ARRAY | Oid::UUID_ARRAY | Oid::BYTEA_ARRAY | Oid::INT2_VECTOR_ARRAY | Oid::XID_ARRAY | Oid::OID_VECTOR_ARRAY | Oid::INTERVAL_ARRAY | Oid::TIMESTAMPTZ_ARRAY | Oid::TIMESTAMP_ARRAY | Oid::INT2_ARRAY | Oid::BOOL_ARRAY | Oid::NUMERIC_ARRAY | Oid::OID_ARRAY | Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY | Oid::NAME_ARRAY
                | Oid::BIT_ARRAY | Oid::VARBIT_ARRAY
                | Oid::REFCURSOR | Oid::POINT_ARRAY | Oid::CHAR_ARRAY | Oid::TEXT_ARRAY | Oid::VARCHAR_ARRAY | Oid::BPCHAR_ARRAY | Oid::ACLITEM_ARRAY | Oid::ACLITEM
                | Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY | Oid::INET_ARRAY | Oid::CIDR_ARRAY
                | Oid::PG_NDISTINCT | Oid::PG_DEPENDENCIES
                | Oid::INT4_RANGE | Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT | Oid::INET | Oid::CIDR | Oid::POINT | Oid::CIRCLE | Oid::BOX | Oid::LINE | Oid::LSEG | Oid::TIME | Oid::TIME_WITH_TIME_ZONE | Oid::XML | Oid::PATH
                | Oid::POLYGON | Oid::TSVECTOR | Oid::TSQUERY | Oid::JSONPATH | Oid::JSONPATH_ARRAY | Oid::JSONB | Oid::JSON | Oid::INTERVAL | Oid::CSTRING | Oid::RECORD | Oid::RECORD_ARRAY | Oid::JSON_ARRAY | Oid::JSONB_ARRAY | Oid::VOID
        ) && !self.is_lob()
    }
    pub fn is_varbinary(&self) -> bool {
        self.is_binary_string() && !self.is_lob()
    }
    pub fn is_text(&self) -> bool {
        self.is_char() || self.is_varchar() || self.is_text_lob() || self.is_composite() || self.enum_element().is_some() || self.record_element().is_some() || self.range_subtype().is_some()
    }
    pub fn is_text_lob(&self) -> bool {
        self.oid() == Oid::TEXT && self.is_lob()
    }
    pub fn is_blob(&self) -> bool {
        self.is_binary_string() && self.is_lob()
    }
    pub fn is_lob(&self) -> bool {
        self.lob_size().is_some()
    }
    pub fn lob_size(&self) -> Option<LobSize> {
        self.0.lob_size()
    }
    pub fn is_binary_string(&self) -> bool {
        matches!(self.oid(), Oid::BYTEA | Oid::UUID | Oid::MACADDR | Oid::MACADDR8 | Oid::BIT | Oid::VARBIT)
    }

    #[inline]
    pub fn text_collation(&self) -> Option<TextCollation> {
        self.is_text().then_some(TextCollation::C)
    }

    /// Normalize the SQL spelling DECIMAL(0,0) and retain diagnostic order.
    pub fn declare_decimal(precision: u64, scale: u64) -> Result<Self, DecimalDeclarationError> {
        use DecimalDeclarationError::*;
        if precision > u64::from(Self::MAX_DECIMAL_PRECISION) {
            return Err(PrecisionTooLarge);
        }
        if scale > u64::from(Self::MAX_DECIMAL_SCALE) {
            return Err(ScaleTooLarge);
        }
        if scale > precision {
            return Err(ScaleExceedsPrecision);
        }
        let precision = if precision == 0 { 10 } else { precision as u8 };
        Self::numeric(precision.into(), scale as i16).ok_or(PrecisionTooLarge)
    }

    pub fn decimal(precision: u8, scale: u8) -> Result<Self, DecimalDeclarationError> {
        if precision == 0 {
            return Err(DecimalDeclarationError::ZeroPrecision);
        }
        Self::declare_decimal(precision.into(), scale.into())
    }

    #[inline]
    pub const fn decimal_parts(&self) -> Option<(u8, u8)> {
        let Some(spec) = self.numeric_spec() else {
            return None;
        };
        if spec.precision > Self::MAX_DECIMAL_PRECISION as u16
            || spec.scale < 0
            || spec.scale > Self::MAX_DECIMAL_SCALE as i16
            || spec.scale > spec.precision as i16
        {
            return None;
        }
        Some((spec.precision as u8, spec.scale as u8))
    }

    pub const fn decimal_precision(&self) -> Option<u8> {
        match self.decimal_parts() {
            Some((precision, _)) => Some(precision),
            None => None,
        }
    }

    pub fn decimal_scale(&self) -> Option<u8> {
        self.decimal_parts().map(|(_, scale)| scale)
    }

    pub fn declare_floating(
        base: Self,
        precision: u64,
        scale: Option<u64>,
    ) -> Result<Self, FloatingDeclarationError> {
        if scale.is_some() {
            return Err(FloatingDeclarationError::UnsupportedModifier);
        }
        if !base.is_floating() || precision > 53 {
            return Err(FloatingDeclarationError::BinaryPrecision);
        }
        Ok(if base.is_f32() && precision > 24 {
            Oid::FLOAT8.sql_type()
        } else {
            base
        })
    }

    pub const MAX_CHAR_WIDTH: u32 = 256;
    pub const MAX_VARBINARY_BYTES: u32 = 65_535;

    pub fn char(max_chars: u32, collation: TextCollation) -> Self {
        Self::character(Oid::BPCHAR, max_chars, collation)
    }

    pub fn varchar(max_chars: u32, collation: TextCollation) -> Self {
        Self::character(Oid::VARCHAR, max_chars, collation)
    }

    pub fn varbinary(max_bytes: u32) -> Self {
        Self(Repr::bounded(Oid::BYTEA, Oid::INVALID, max_bytes))
    }

    #[inline]
    pub const fn binary_width(&self) -> Option<u32> {
        if let Some(ty @ (Oid::UUID | Oid::MACADDR | Oid::MACADDR8)) = self.builtin() {
            Some(ty.len_bytes() as u32)
        } else if matches!(self.builtin(), Some(Oid::BIT | Oid::VARBIT)) {
            // In row images each bit is one digit. Unbounded columns are
            // still subject to the physical row limit at encoding time.
            Some(if self.0.typmod() < 0 { i32::MAX as u32 } else { self.0.typmod() as u32 })
        } else if matches!(self.builtin(), Some(Oid::BYTEA)) {
            self.0.width()
        } else {
            None
        }
    }

    /// Declared width of a single unit, independent of the total LOB limit.
    pub fn max_bytes_per_unit(&self) -> Option<u8> {
        if let Some(rule) = self.text_collation() {
            Some(rule.charset().max_bytes_per_char())
        } else if self.is_binary_string() {
            Some(1)
        } else {
            None
        }
    }

    pub fn max_bytes(&self) -> Option<u32> {
        if let Some(length) = self.max_chars() {
            return length.checked_mul(self.max_bytes_per_unit()?.into());
        }
        self.binary_width()
            .or_else(|| self.lob_size().map(LobSize::max_bytes))
    }

    pub fn text(size: LobSize, collation: TextCollation) -> Self {
        let oid = match collation {
            TextCollation::C => Oid::C_COLLATION,
        };
        Self(Repr::lob(Oid::TEXT, oid, size))
    }

    pub const fn blob(size: LobSize) -> Self {
        Self(Repr::lob(Oid::BYTEA, Oid::INVALID, size))
    }

    pub fn collation(&self) -> Option<TextCollation> {
        self.text_collation()
    }

    /// Scale used by SQL numeric inference, or -1 when unspecified.
    pub fn scale(&self) -> i16 {
        if let Some(spec) = self.numeric_spec() {
            spec.scale
        } else if self.is_integer() {
            0
        } else {
            -1
        }
    }
}

#[cfg(test)]
mod tests;
