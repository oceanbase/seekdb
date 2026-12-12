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

//! Logical SQL types shared by binders and scalar execution.

pub mod cast;
pub mod column;
pub mod declaration;
pub mod collation;
pub mod expression;
pub mod query;
mod ddl_history;

pub use ddl_history::is_table_ddl_operation;
pub use sql_decimal::DecimalType;
use std::num::NonZeroU32;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlType {
    Domain(DomainType),
    /// The result type of a bare, untyped SQL NULL.
    Null,
    Integer(IntegerType),
    Bit(BitType),
    Decimal(DecimalType),
    Floating(FloatingType),
    Varchar(CharacterType),
    Varbinary(BinaryStringType),
    Char(CharacterType),
    Binary(BinaryStringType),
    Text(TextLobType),
    Blob(LobKind),
    Json,
    Geometry,
    EnumSet(EnumSetId),
    EnumSetInner(EnumSetKind, TextType),
    Temporal(TemporalType),
}

/// Built-in domains with a validated, canonical UTF-8 representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DomainType {
    Record,
    Boolean,
    Name,
    Tid,
    Xid,
    OidVector,
    Point,
    Lseg,
    Path,
    Box,
    Polygon,
    Money,
    Interval,
    IntegerArray(IntegerWidth),
    FloatArray(FloatingWidth),
}

/// Fixed two-decimal monetary values in the default monetary locale.
pub fn money_cents(input: &str) -> Option<i64> {
    let input = input.trim();
    let negative = input.starts_with('-');
    let amount = input.strip_prefix(['-', '+']).unwrap_or(input);
    let amount = amount.strip_prefix('$').unwrap_or(amount);
    let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
    if whole.is_empty() && fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut value = 0i128;
    for (i, digits) in whole.split(',').enumerate() {
        if (i != 0 && digits.len() != 3) || (whole.contains(',') && (digits.is_empty() || digits.len() > 3)) {
            return None;
        }
        for digit in digits.bytes() {
            if !digit.is_ascii_digit() { return None; }
            value = value.checked_mul(10)?.checked_add(i128::from(digit - b'0'))?;
        }
    }
    let mut digits = fraction.bytes().map(|b| i128::from(b - b'0'));
    for _ in 0..2 {
        value = value.checked_mul(10)?.checked_add(digits.next().unwrap_or(0))?;
    }
    if digits.next().is_some_and(|n| n >= 5) { value = value.checked_add(1)?; }
    i64::try_from(if negative { -value } else { value }).ok()
}

pub fn format_money(value: i64) -> String {
    let amount = value.unsigned_abs();
    let whole = (amount / 100).to_string();
    let mut output = String::from(if value < 0 { "-$" } else { "$" });
    for (i, digit) in whole.chars().enumerate() {
        if i != 0 && (whole.len() - i).is_multiple_of(3) { output.push(','); }
        output.push(digit);
    }
    output.push_str(&format!(".{:02}", amount % 100));
    output
}

/// Append one non-null field to a PostgreSQL composite literal.
/// Empty strings need quotes to distinguish them from a null field.
pub fn append_record_field(output: &mut Vec<u8>, text: &[u8]) {
    let quote = text.is_empty() || text.iter().any(|c|
        matches!(c, b',' | b'(' | b')' | b'"' | b'\\') || c.is_ascii_whitespace());
    if quote { output.push(b'"'); }
    for &c in text {
        if matches!(c, b'"' | b'\\') { output.push(c); }
        output.push(c);
    }
    if quote { output.push(b'"'); }
}

impl DomainType {
    pub const fn text_type(self) -> TextType {
        TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Implicit)
    }
}

/// A resolved definition in the type table of the current compilation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EnumSetId(pub usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FloatingWidth {
    Single,
    Double,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FloatingType {
    pub width: FloatingWidth,
    pub unsigned: bool,
    accuracy: FloatingAccuracy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FloatingAccuracy {
    Unscaled,
    Fixed { digits: u8, scale: u8 },
    Expression { scale: u8 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FloatingDeclarationError {
    BinaryPrecision,
    DisplayWidth,
    ScaleTooLarge,
    ScaleExceedsPrecision,
}

impl FloatingType {
    pub const MAX_SCALE: u8 = 30;
    pub const SINGLE: Self = Self::unscaled(FloatingWidth::Single, false);
    pub const DOUBLE: Self = Self::unscaled(FloatingWidth::Double, false);

    pub const fn unscaled(width: FloatingWidth, unsigned: bool) -> Self {
        Self { width, unsigned, accuracy: FloatingAccuracy::Unscaled }
    }

    pub fn declare(
        width: FloatingWidth,
        unsigned: bool,
        precision: u64,
        scale: Option<u64>,
    ) -> Result<Self, FloatingDeclarationError> {
        use FloatingDeclarationError::*;
        if let Some(scale) = scale {
            if scale > u64::from(Self::MAX_SCALE) {
                return Err(ScaleTooLarge);
            }
            if precision > u64::from(u8::MAX) || precision == 0 && scale == 0 {
                return Err(DisplayWidth);
            }
            if precision < scale {
                return Err(ScaleExceedsPrecision);
            }
            return Ok(Self {
                width,
                unsigned,
                accuracy: FloatingAccuracy::Fixed { digits: precision as u8, scale: scale as u8 },
            });
        }
        if precision > 53 {
            return Err(BinaryPrecision);
        }
        let width = if !unsigned && precision > 24 { FloatingWidth::Double } else { width };
        Ok(Self::unscaled(width, unsigned))
    }

    pub fn computed(width: FloatingWidth, scale: Option<u8>) -> Self {
        let accuracy = scale.filter(|&scale| scale <= Self::MAX_SCALE)
            .map_or(FloatingAccuracy::Unscaled, |scale| FloatingAccuracy::Expression { scale });
        Self { width, unsigned: false, accuracy }
    }

    pub const fn scale(self) -> Option<u8> {
        match self.accuracy {
            FloatingAccuracy::Unscaled => None,
            FloatingAccuracy::Fixed { scale, .. } | FloatingAccuracy::Expression { scale } => Some(scale),
        }
    }

    pub const fn fixed_digits(self) -> Option<(u8, u8)> {
        match self.accuracy {
            FloatingAccuracy::Fixed { digits, scale } => Some((digits, scale)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum IntegerWidth {
    Bits8 = 8,
    Bits16 = 16,
    Bits24 = 24,
    Bits32 = 32,
    Bits64 = 64,
}

impl IntegerWidth {
    pub const fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            8 => Some(Self::Bits8),
            16 => Some(Self::Bits16),
            24 => Some(Self::Bits24),
            32 => Some(Self::Bits32),
            64 => Some(Self::Bits64),
            _ => None,
        }
    }

    pub const fn unsigned_max(self) -> u64 {
        u64::MAX >> (u64::BITS - self as u32)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum IntegerType {
    Signed(IntegerWidth),
    Unsigned(IntegerWidth),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BitType(u8);

impl BitType {
    pub const MAX_WIDTH: u8 = 64;

    pub fn declare(width: u64) -> Option<Self> {
        (width <= u64::from(Self::MAX_WIDTH)).then(|| Self(width.max(1) as u8))
    }

    pub const fn width(self) -> u8 {
        self.0
    }

    pub const fn max_value(self) -> u64 {
        u64::MAX >> (Self::MAX_WIDTH - self.width())
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FractionalSecondsPrecision(u8);

impl FractionalSecondsPrecision {
    pub const MAX: u8 = 6;

    pub fn new(digits: u64) -> Option<Self> {
        (digits <= u64::from(Self::MAX)).then_some(Self(digits as u8))
    }

    pub const fn digits(self) -> u8 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemporalType {
    Date,
    DateTime(FractionalSecondsPrecision),
    Time(FractionalSecondsPrecision),
    Timestamp(FractionalSecondsPrecision),
    Year,
}

/// The input to temporal declaration validation before precision has been checked.
pub enum TemporalDeclaration {
    Date,
    DateTime(u64),
    Time(u64),
    Timestamp(u64),
    Year,
}

impl TemporalDeclaration {
    pub fn bind(self) -> Result<TemporalType, u64> {
        let (precision, make): (u64, fn(FractionalSecondsPrecision) -> TemporalType) = match self {
            Self::Date => return Ok(TemporalType::Date),
            Self::Year => return Ok(TemporalType::Year),
            Self::DateTime(precision) => (precision, TemporalType::DateTime),
            Self::Time(precision) => (precision, TemporalType::Time),
            Self::Timestamp(precision) => (precision, TemporalType::Timestamp),
        };
        FractionalSecondsPrecision::new(precision).map(make).ok_or(precision)
    }
}

impl TemporalType {
    pub fn same_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }

    pub fn converts_from_without_context(self, source: Self) -> bool {
        use TemporalType::*;
        self.same_kind(source)
            || matches!((source, self), (Date, DateTime(_) | Time(_)) | (DateTime(_), Date | Time(_)))
    }

    pub fn converts_using_time_zone(self, source: Self) -> bool {
        use TemporalType::*;
        matches!((source, self), (Timestamp(_), Date | DateTime(_) | Time(_)) | (Date | DateTime(_), Timestamp(_)))
    }

    pub fn converts_using_statement_date(self, source: Self) -> bool {
        matches!((source, self), (Self::Time(_), Self::Date | Self::DateTime(_) | Self::Timestamp(_)))
    }

    pub fn common_choice_type(self, other: Self) -> Option<Self> {
        use TemporalType::*;
        Some(match (self, other) {
            (Date, Date) => Date,
            (Year, Year) => Year,
            (DateTime(left), DateTime(right)) => DateTime(left.max(right)),
            (Time(left), Time(right)) => Time(left.max(right)),
            (Timestamp(left), Timestamp(right)) => Timestamp(left.max(right)),
            (Date, DateTime(precision) | Timestamp(precision))
            | (DateTime(precision) | Timestamp(precision), Date) => DateTime(precision),
            (DateTime(left), Timestamp(right)) | (Timestamp(right), DateTime(left)) => {
                DateTime(left.max(right))
            }
            _ => return None,
        })
    }

    pub const fn fractional_seconds(self) -> Option<FractionalSecondsPrecision> {
        match self {
            Self::Date | Self::Year => None,
            Self::DateTime(precision) | Self::Time(precision) | Self::Timestamp(precision) => {
                Some(precision)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct TextType {
    pub collation: SqlCollation,
    pub coercibility: CollationCoercibility,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SqlCollation {
    Supported(TextCollation),
    Other(u16),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
#[repr(u8)]
pub enum CollationCoercibility {
    Explicit = 0,
    None = 1,
    Implicit = 2,
    SystemConstant = 3,
    Coercible = 4,
    Numeric = 5,
    Ignorable = 6,
    Invalid = 7,
}

impl TryFrom<u8> for CollationCoercibility {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0 => Self::Explicit,
            1 => Self::None,
            2 => Self::Implicit,
            3 => Self::SystemConstant,
            4 => Self::Coercible,
            5 => Self::Numeric,
            6 => Self::Ignorable,
            7 => Self::Invalid,
            _ => return Err(()),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CharacterSet {
    Utf8mb4,
    Binary,
}

impl CharacterSet {
    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Utf8mb4 => "utf8mb4",
            Self::Binary => "binary",
        }
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"binary") {
            Some(Self::Binary)
        } else if [b"utf8mb4".as_slice(), b"utf8mb3", b"utf8"].iter().any(|alias| alias.eq_ignore_ascii_case(name)) {
            Some(Self::Utf8mb4)
        } else {
            None
        }
    }

    pub const fn default_collation(self) -> Option<TextCollation> {
        match self {
            Self::Utf8mb4 => Some(TextCollation::Utf8mb4GeneralCi),
            Self::Binary => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TextCollation {
    Utf8mb4Bin,
    Utf8mb4GeneralCi,
    Utf8mb4UnicodeCi,
}

impl TextCollation {
    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Utf8mb4Bin => "utf8mb4_bin",
            Self::Utf8mb4GeneralCi => "utf8mb4_general_ci",
            Self::Utf8mb4UnicodeCi => "utf8mb4_unicode_ci",
        }
    }

    pub const fn catalog_id(self) -> u16 {
        match self {
            Self::Utf8mb4GeneralCi => column::UTF8MB4_GENERAL_CI,
            Self::Utf8mb4Bin => 46,
            Self::Utf8mb4UnicodeCi => 224,
        }
    }

    pub fn from_catalog_id(id: u16) -> Option<Self> {
        [Self::Utf8mb4GeneralCi, Self::Utf8mb4Bin, Self::Utf8mb4UnicodeCi]
            .into_iter()
            .find(|collation| collation.catalog_id() == id)
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"utf8mb4_bin") {
            Some(Self::Utf8mb4Bin)
        } else if name.eq_ignore_ascii_case(b"utf8mb4_general_ci") {
            Some(Self::Utf8mb4GeneralCi)
        } else if name.eq_ignore_ascii_case(b"utf8mb4_unicode_ci") {
            Some(Self::Utf8mb4UnicodeCi)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnumSetKind {
    Enum,
    Set,
}

/// Resolved labels in declaration order. Ordinals and masks are relative to
/// this definition. Cloning shares the labels with compiled expressions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnumSetType {
    kind: EnumSetKind,
    labels: Arc<[Arc<[u8]>]>,
    collation: TextCollation,
}

impl EnumSetType {
    pub fn new(kind: EnumSetKind, labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        if labels.is_empty() || labels.len() > usize::from(u16::MAX) {
            return None;
        }
        Some(Self { kind, labels: labels.into(), collation })
    }

    pub fn kind(&self) -> EnumSetKind {
        self.kind
    }

    pub fn labels(&self) -> &[Arc<[u8]>] {
        &self.labels
    }

    pub fn collation(&self) -> TextCollation {
        self.collation
    }
}

#[cfg(test)]
mod enum_set_tests {
    use super::*;

    #[test]
    fn enum_set_definition_includes_order_kind_and_collation() {
        let a = Arc::<[u8]>::from(b"a".as_slice());
        let b = Arc::<[u8]>::from(b"b".as_slice());
        let en = |labels, collation| EnumSetType::new(EnumSetKind::Enum, labels, collation).unwrap();
        let ci = TextCollation::Utf8mb4GeneralCi;
        let original = en(vec![a.clone(), b.clone()], ci);
        assert_eq!(original, original.clone());
        assert_ne!(original, en(vec![b.clone(), a.clone()], ci));
        assert_ne!(original, en(vec![a.clone(), b.clone()], TextCollation::Utf8mb4Bin));
        assert_ne!(original, EnumSetType::new(EnumSetKind::Set, vec![a, b], ci).unwrap());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CharacterType {
    pub max_chars: u32,
    pub text: TextType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LobKind {
    Tiny,
    Regular,
    Medium,
    Long,
}

impl LobKind {
    /// Select the storage tier for TEXT(M) or BLOB(M). The declaration
    /// thresholds include one byte beyond each tier's assignment limit.
    pub fn from_regular_width(width: u32, bytes_per_unit: NonZeroU32) -> Result<Self, u32> {
        if width == 0 {
            return Ok(Self::Regular);
        }
        let unit = bytes_per_unit.get();
        let limit = (Self::Long.max_bytes() + 1) / unit;
        if width > limit {
            return Err(limit);
        }
        let bytes = width * unit;
        Ok([Self::Tiny, Self::Regular, Self::Medium]
            .into_iter()
            .find(|kind| bytes <= kind.max_bytes() + 1)
            .unwrap_or(Self::Long))
    }

    pub const fn max_bytes(self) -> u32 {
        match self {
            Self::Tiny => (1 << 8) - 1,
            Self::Regular => (1 << 16) - 1,
            Self::Medium => (1 << 24) - 1,
            Self::Long => (1 << 29) - 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextLobType {
    pub kind: LobKind,
    pub text: TextType,
}

#[cfg(test)]
mod lob_tests {
    use super::*;

    #[test]
    fn regular_lob_width_uses_declaration_thresholds() {
        let binary = NonZeroU32::new(1).unwrap();
        let utf8mb4 = NonZeroU32::new(4).unwrap();
        assert_eq!(LobKind::from_regular_width(0, binary), Ok(LobKind::Regular));
        for (width, unit, kind) in [
            (256, binary, LobKind::Tiny),
            (257, binary, LobKind::Regular),
            (64, utf8mb4, LobKind::Tiny),
            (65, utf8mb4, LobKind::Regular),
            (16_384, utf8mb4, LobKind::Regular),
            (16_385, utf8mb4, LobKind::Medium),
            (4_194_304, utf8mb4, LobKind::Medium),
            (4_194_305, utf8mb4, LobKind::Long),
            (134_217_727, utf8mb4, LobKind::Long),
        ] {
            assert_eq!(LobKind::from_regular_width(width, unit), Ok(kind));
        }
        assert_eq!(LobKind::from_regular_width(134_217_728, utf8mb4), Err(134_217_727));
        assert_eq!(LobKind::from_regular_width(u32::MAX, binary), Err(536_870_911));
    }
}

impl CharacterType {
    pub const MAX_BYTES: usize = 1024 * 1024;
    pub const MAX_CHAR_WIDTH: u32 = 256;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BinaryStringType {
    pub max_bytes: u32,
    pub coercibility: CollationCoercibility,
}

impl BinaryStringType {
    pub const MAX_VARBINARY_BYTES: u32 = 65_535;
}

impl TextType {
    pub const fn utf8mb4(collation: TextCollation, coercibility: CollationCoercibility) -> Self {
        Self {
            collation: SqlCollation::Supported(collation),
            coercibility,
        }
    }

    /// Merge supported collations of the same character set. A comparison
    /// with conflicting equal-strength nonbinary collations needs SQL diagnostics.
    pub fn merge_utf8mb4(self, other: Self) -> Option<Self> {
        use CollationCoercibility::{Explicit, Invalid};
        use TextCollation::Utf8mb4Bin;
        let (SqlCollation::Supported(left), SqlCollation::Supported(right)) =
            (self.collation, other.collation)
        else {
            return None;
        };
        if self.coercibility == Invalid || other.coercibility == Invalid {
            return None;
        }
        if self.coercibility < other.coercibility {
            return Some(self);
        }
        if other.coercibility < self.coercibility {
            return Some(other);
        }
        if left == right {
            return Some(self);
        }
        if self.coercibility == Explicit {
            return None;
        }
        match (left, right) {
            (Utf8mb4Bin, _) => Some(self),
            (_, Utf8mb4Bin) => Some(other),
            _ => None,
        }
    }
}
