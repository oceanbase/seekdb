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

use crate::collection_definition::{self, CollectionError};
use sql_decimal::{DecimalType, DeclarationError};
use sql_parser::{
    bind_bit_declaration, bind_integer_declaration, bind_string_declaration, bind_temporal_declaration,
    floating_declaration, string_declaration_width, type_parameter_integer_part,
    GeometryType, IntegerDeclarationError, Node, NodeKind, TemporalDeclarationError, TypeName, TypeSyntax,
};
use sql_types::{BitType, IntegerType, IntegerWidth, TemporalType};

#[derive(Clone, Copy)]
pub enum DecimalStorage {
    Signed,
    Unsigned,
    DecimalInt,
}

pub struct DecimalColumnType {
    pub ty: DecimalType,
    pub storage: DecimalStorage,
    pub zerofill: bool,
}

pub struct IntegerColumnType {
    pub ty: IntegerType,
    pub display_width: i16,
    pub zerofill: bool,
}

pub struct FloatingColumnType {
    pub double_precision: bool,
    pub unsigned: bool,
    pub precision: i16,
    pub scale: i16,
    pub zerofill: bool,
}

pub enum TemporalStorage {
    Date,
    DateTime,
    MySqlDate,
    MySqlDateTime,
    Time,
    Timestamp,
    Year,
}

pub struct TemporalColumnType {
    pub storage: TemporalStorage,
    pub precision: i16,
    pub scale: i16,
}

#[derive(Clone, Copy)]
pub enum CharacterStorage {
    Char,
    Varchar,
    TinyText,
    Text,
    MediumText,
    LongText,
    Enum,
    Set,
}

pub struct CharacterColumnType<'a> {
    pub storage: CharacterStorage,
    pub length: Option<i32>,
    pub charset: Option<&'a [u8]>,
    pub collation: Option<&'a [u8]>,
    pub binary_encoding: bool,
    pub binary_collation: bool,
    pub string_lob: bool,
    // Catalog errors precede the fixed CHAR length diagnostic.
    pub length_error_limit: Option<i32>,
}

impl CharacterColumnType<'_> {
    fn allows_column_collation(&self) -> bool {
        !(self.binary_encoding && matches!(self.storage, CharacterStorage::Char | CharacterStorage::Varchar))
    }
}

pub struct ColumnTypeOptions {
    pub enable_decimal_int: bool,
    pub convert_real_to_decimal: bool,
    pub mysql_compatible_dates: bool,
    pub for_pl: bool,
}

pub enum ColumnType<'a> {
    Integer(IntegerColumnType),
    Decimal(DecimalColumnType),
    Floating(FloatingColumnType),
    Temporal(TemporalColumnType),
    Bit(BitType),
    Character(CharacterColumnType<'a>),
    Json,
    Geometry(GeometryType),
    Collection,
}

pub use sql_parser::INTEGER_DISPLAY_WIDTH_LIMIT as DISPLAY_WIDTH_LIMIT;
pub const FLOATING_SCALE_LIMIT: i16 = 30;
const FLOATING_PRECISION_LIMIT: i16 = 53;
const FLOAT_PRECISION_LIMIT: i16 = 24;
const UNSPECIFIED: i16 = -1;

pub enum ColumnTypeError<'a> {
    InvalidParameter(&'a [u8]),
    DisplayWidthTooLarge,
    BitWidthTooLarge,
    TemporalScaleTooLarge(i16),
    CharacterLengthTooLarge(i32),
    FloatingScaleTooLarge(i16),
    InvalidFloatingPrecision,
    InvalidDeclaration(DeclarationError, u64, u64),
    Collection(CollectionError),
}

fn parse_digits(digits: &[u8]) -> u64 {
    digits.iter().fold(0u64, |value, &digit| {
        value.saturating_mul(10).saturating_add(u64::from(digit - b'0'))
    })
}

impl<'a> From<IntegerDeclarationError<'a>> for ColumnTypeError<'a> {
    fn from(error: IntegerDeclarationError<'a>) -> Self {
        match error {
            IntegerDeclarationError::InvalidParameter(text) => Self::InvalidParameter(text),
            IntegerDeclarationError::DisplayWidthTooLarge => Self::DisplayWidthTooLarge,
        }
    }
}

impl From<CollectionError> for ColumnTypeError<'_> {
    fn from(error: CollectionError) -> Self {
        Self::Collection(error)
    }
}

impl IntegerColumnType {
    fn from_syntax<'a>(syntax: &TypeSyntax<'a>) -> Result<Option<Self>, ColumnTypeError<'a>> {
        use IntegerType::*;
        use IntegerWidth::*;
        let Some(declaration) = bind_integer_declaration(syntax)? else {
            return Ok(None);
        };
        let display_width = declaration.declared_display_width.unwrap_or(match declaration.ty {
            Signed(Bits8) => 4,
            Unsigned(Bits8) => 3,
            Signed(Bits16) => 6,
            Unsigned(Bits16) => 5,
            Signed(Bits24) => 9,
            Unsigned(Bits24) => 8,
            Signed(Bits32) => 11,
            Unsigned(Bits32) => 10,
            Signed(Bits64) | Unsigned(Bits64) => 20,
        });
        Ok(Some(Self { ty: declaration.ty, display_width, zerofill: syntax.zerofill }))
    }
}

impl DecimalColumnType {
    fn from_syntax<'a>(
        syntax: &TypeSyntax<'a>,
        enable_decimal_int: bool,
        convert_real_to_decimal: bool,
    ) -> Result<Self, ColumnTypeError<'a>> {
        let (precision, scale) = numeric_parameters(syntax, 10)?;
        Self::from_parameters(precision, scale, syntax, enable_decimal_int, convert_real_to_decimal)
    }

    fn from_parameters<'a>(
        precision: u64,
        scale: u64,
        syntax: &TypeSyntax<'a>,
        enable_decimal_int: bool,
        convert_real_to_decimal: bool,
    ) -> Result<Self, ColumnTypeError<'a>> {
        let ty = DecimalType::declare(precision, scale)
            .map_err(|err| ColumnTypeError::InvalidDeclaration(err, precision, scale))?;
        let storage = if syntax.is_unsigned || syntax.zerofill {
            DecimalStorage::Unsigned
        } else if enable_decimal_int && !convert_real_to_decimal {
            DecimalStorage::DecimalInt
        } else {
            DecimalStorage::Signed
        };
        Ok(Self {
            ty,
            storage,
            zerofill: syntax.zerofill,
        })
    }
}

fn numeric_parameters<'a>(
    syntax: &TypeSyntax<'a>,
    default_precision: u64,
) -> Result<(u64, u64), ColumnTypeError<'a>> {
    let mut precision = if syntax.has_precision { syntax.precision } else { default_precision };
    let mut scale = syntax.scale;
    for (parameter, value) in syntax.parameters.iter().zip([&mut precision, &mut scale]) {
        if let Some(integer) = type_parameter_integer_part(parameter)? {
            *value = integer;
        }
    }
    Ok((precision, scale))
}

fn temporal_type<'a>(
    syntax: &TypeSyntax<'a>,
    mysql_compatible_dates: bool,
) -> Result<Option<TemporalColumnType>, ColumnTypeError<'a>> {
    use TemporalStorage::*;
    let Some(logical) = bind_temporal_declaration(syntax).map_err(|error| match error {
        TemporalDeclarationError::InvalidParameter(error) => ColumnTypeError::from(error),
        TemporalDeclarationError::FractionalPrecisionTooLarge(precision) => {
            ColumnTypeError::TemporalScaleTooLarge(i16::try_from(precision).unwrap_or(i16::MAX))
        }
    })? else {
        return Ok(None);
    };
    let scale = logical.fractional_seconds().map_or(0, |precision| i16::from(precision.digits()));
    let (storage, base_precision) = match logical {
        TemporalType::Date if mysql_compatible_dates => (MySqlDate, 10),
        TemporalType::Date => (Date, 10),
        TemporalType::DateTime(_) if mysql_compatible_dates => (MySqlDateTime, 19),
        TemporalType::DateTime(_) => (DateTime, 19),
        TemporalType::Timestamp(_) => (Timestamp, 19),
        TemporalType::Time(_) => (Time, 10),
        TemporalType::Year => (Year, 4),
    };
    Ok(Some(TemporalColumnType { storage, precision: base_precision + scale, scale }))
}

pub(crate) fn character_type<'a>(
    syntax: &TypeSyntax<'a>,
    for_pl: bool,
) -> Result<Option<CharacterColumnType<'a>>, ColumnTypeError<'a>> {
    use CharacterStorage::*;
    use TypeName as T;
    let (storage, binary_encoding) = match syntax.name {
        T::Char => (Char, false),
        T::Binary => (Char, true),
        T::VarChar => (Varchar, false),
        T::VarBinary => (Varchar, true),
        T::TinyText => (TinyText, false),
        T::TinyBlob => (TinyText, true),
        T::Text => (Text, false),
        T::Blob => (Text, true),
        T::MediumText | T::String => (MediumText, false),
        T::MediumBlob => (MediumText, true),
        T::LongText => (LongText, false),
        T::LongBlob => (LongText, true),
        T::Enum => (Enum, false),
        T::Set => (Set, false),
        _ => return Ok(None),
    };
    let pl_declaration = for_pl.then(|| bind_string_declaration(syntax)).flatten();
    let (length, length_error_limit) = if let Some(declaration) = pl_declaration {
        let exceeded_limit = declaration.exceeded_limit().map(|limit| limit as i32);
        if declaration.binary {
            if let Some(limit) = exceeded_limit {
                return Err(ColumnTypeError::CharacterLengthTooLarge(limit));
            }
        }
        (declaration.width as i32, exceeded_limit)
    } else if for_pl && matches!(syntax.name, T::Text | T::Blob) {
        (string_declaration_width(syntax, 0) as i32, None)
    } else {
        let default_length = u64::from(matches!(storage, Char));
        let mut length = if syntax.has_length { syntax.length } else { default_length };
        if let Some(parameter) = syntax.parameters.first().filter(|node| node.kind() == NodeKind::Number) {
            let text = parameter.as_text();
            length = parse_digits(text.split(|&byte| byte == b'.').next().unwrap_or_default());
        }
        let length = length.min(i32::MAX as u64) as i32;
        const MAX_CHAR_LENGTH: i32 = 256;
        let length_error_limit = (!binary_encoding && matches!(storage, Char) && length > MAX_CHAR_LENGTH)
            .then_some(MAX_CHAR_LENGTH);
        (length, length_error_limit)
    };
    Ok(Some(CharacterColumnType {
        storage,
        length: (!matches!(storage, Enum | Set)).then_some(length),
        charset: syntax.has_charset.then_some(syntax.charset),
        collation: syntax.has_collation.then_some(syntax.collation),
        binary_encoding,
        binary_collation: syntax.binary,
        string_lob: syntax.name == T::String,
        length_error_limit,
    }))
}

impl<'a> ColumnType<'a> {
    pub fn bind(
        node: &'a Node,
        options: ColumnTypeOptions,
    ) -> Result<Option<Self>, ColumnTypeError<'a>> {
        let Some(syntax) = node.declared_type() else {
            return Ok(None);
        };
        match syntax.name {
            TypeName::Decimal => {
                DecimalColumnType::from_syntax(&syntax, options.enable_decimal_int, options.convert_real_to_decimal)
                    .map(|ty| Some(Self::Decimal(ty)))
            }
            TypeName::Float | TypeName::Double => {
                Self::bind_floating(&syntax, options.convert_real_to_decimal).map(Some)
            }
            TypeName::Date | TypeName::DateTime | TypeName::Timestamp | TypeName::Time | TypeName::Year => {
                temporal_type(&syntax, options.mysql_compatible_dates).map(|ty| ty.map(Self::Temporal))
            }
            TypeName::Bit => bind_bit_declaration(&syntax)
                .map(|ty| Some(Self::Bit(ty)))
                .map_err(|error| match error {
                    IntegerDeclarationError::DisplayWidthTooLarge => ColumnTypeError::BitWidthTooLarge,
                    IntegerDeclarationError::InvalidParameter(text) => ColumnTypeError::InvalidParameter(text),
                }),
            TypeName::Json => Ok(Some(Self::Json)),
            TypeName::Geometry => Ok(Some(Self::Geometry(syntax.geometry))),
            TypeName::Array | TypeName::Vector | TypeName::Map | TypeName::SparseVector => {
                // An overflowing vector dimension used to fail before its nested storage descriptor is built.
                for parameter in syntax.parameters {
                    type_parameter_integer_part(parameter)?;
                }
                Ok(Some(Self::Collection))
            }
            _ => match IntegerColumnType::from_syntax(&syntax)? {
                Some(ty) => Ok(Some(Self::Integer(ty))),
                None => character_type(&syntax, options.for_pl).map(|ty| ty.map(Self::Character)),
            },
        }
    }

    fn bind_floating(
        syntax: &TypeSyntax<'a>,
        convert_real_to_decimal: bool,
    ) -> Result<Self, ColumnTypeError<'a>> {
        let declaration = floating_declaration(syntax)?
            .ok_or(ColumnTypeError::InvalidFloatingPrecision)?;
        let precision = if syntax.has_precision { declaration.precision } else { 0 };
        let scale = declaration.scale.unwrap_or(0);
        if convert_real_to_decimal && syntax.has_precision && syntax.has_scale {
            return DecimalColumnType::from_parameters(precision, scale, syntax, false, true)
                .map(Self::Decimal);
        }

        let unsigned = declaration.unsigned;
        let mut precision = if syntax.has_precision {
            precision.min(i16::MAX as u64) as i16
        } else {
            UNSPECIFIED
        };
        let mut scale = if syntax.has_scale { scale.min(i16::MAX as u64) as i16 } else { UNSPECIFIED };
        if scale > FLOATING_SCALE_LIMIT {
            return Err(ColumnTypeError::FloatingScaleTooLarge(scale));
        }
        if scale == UNSPECIFIED && precision > FLOATING_PRECISION_LIMIT {
            return Err(ColumnTypeError::InvalidFloatingPrecision);
        }
        if scale != UNSPECIFIED && (precision > DISPLAY_WIDTH_LIMIT || (scale == 0 && precision == 0)) {
            return Err(ColumnTypeError::DisplayWidthTooLarge);
        }
        if precision < scale {
            return Err(ColumnTypeError::InvalidDeclaration(
                DeclarationError::ScaleExceedsPrecision, precision as u64, scale as u64,
            ));
        }
        if precision <= 0 && scale <= 0 {
            precision = UNSPECIFIED;
            scale = UNSPECIFIED;
        }
        Ok(Self::Floating(FloatingColumnType {
            // Only the signed FLOAT precision form is promoted.
            double_precision: syntax.name == TypeName::Double
                || (!unsigned && scale == UNSPECIFIED && precision > FLOAT_PRECISION_LIMIT),
            unsigned,
            precision,
            scale,
            zerofill: syntax.zerofill,
        }))
    }
}

pub enum ColumnNameError<'a> {
    WrongDatabase(&'a [u8]),
    WrongTable(&'a [u8]),
    Invalid(&'a [u8]),
    TooLong(&'a [u8]),
    Missing,
}

pub fn bind_column_name<'a>(
    reference: &'a Node,
    database: &[u8],
    table: &[u8],
) -> Result<&'a [u8], ColumnNameError<'a>> {
    let parts = sql_parser::query::name_parts(reference);
    let (column, qualifiers) = parts.split_last().ok_or(ColumnNameError::Missing)?;
    match qualifiers {
        [db, _] if db.as_text() != database => {
            return Err(ColumnNameError::WrongDatabase(db.as_text()));
        }
        [.., owner] if owner.as_text() != table => {
            return Err(ColumnNameError::WrongTable(owner.as_text()));
        }
        _ => {}
    }
    let name = column.as_text();
    const MAX_CHARACTERS: usize = 128;
    if name.len() > MAX_CHARACTERS * 3 {
        return Err(ColumnNameError::TooLong(name));
    }
    if name.is_empty() || name.ends_with(b" ") || name.contains(&0xff) {
        return Err(ColumnNameError::Invalid(name));
    }
    let characters: usize = name
        .utf8_chunks()
        .map(|chunk| chunk.valid().chars().count() + chunk.invalid().len())
        .sum();
    if characters > MAX_CHARACTERS {
        return Err(ColumnNameError::TooLong(name));
    }
    Ok(name)
}

#[derive(Clone, Copy)]
pub enum ColumnNullability {
    Implicit,
    Nullable,
    Required,
}

pub(crate) struct GeneratedColumn {
    pub expression: sql_parser::Span,
    pub stored: bool,
    pub pad_char: bool,
}

pub(crate) fn bind_generated_column(
    node: &Node,
    definition: &sql_parser::ColumnDefinition<'_>,
    pad_char: bool,
) -> Option<GeneratedColumn> {
    let expression = node.generated_expression()?.span();
    Some(GeneratedColumn {
        expression,
        stored: definition.generation == sql_parser::ColumnGeneration::Stored,
        pad_char,
    })
}

#[derive(Clone, Copy)]
pub(crate) enum ColumnVisibility {
    Implicit,
    Visible,
    Invisible,
    Forbidden,
}

pub(crate) fn bind_visibility(attributes: &[Node], disallow_invisible: bool) -> ColumnVisibility {
    let mut visibility = ColumnVisibility::Implicit;
    for attribute in attributes {
        match attribute.kind() {
            NodeKind::ColumnInvisible if disallow_invisible => return ColumnVisibility::Forbidden,
            NodeKind::ColumnInvisible => visibility = ColumnVisibility::Invisible,
            NodeKind::ColumnVisible => visibility = ColumnVisibility::Visible,
            _ => (),
        }
    }
    visibility
}

pub struct ColumnDeclaration<'a> {
    pub name: &'a [u8],
    pub ty: Option<ColumnType<'a>>,
    pub collation_override: Option<&'a [u8]>,
    pub collection_descriptor: Option<String>,
    pub enum_set_members: Vec<std::borrow::Cow<'a, [u8]>>,
    pub nullability: Option<ColumnNullability>,
}

pub enum ColumnDeclarationError<'a> {
    Name(ColumnNameError<'a>),
    Type(&'a [u8], ColumnTypeError<'a>),
    ConflictingNullability(&'a [u8]),
}

impl<'a> ColumnDeclaration<'a> {
    pub fn bind(
        node: &'a Node,
        database: &[u8],
        table: &[u8],
        options: ColumnTypeOptions,
    ) -> Result<Self, ColumnDeclarationError<'a>> {
        let definition = node
            .as_column_definition()
            .ok_or(ColumnDeclarationError::Name(ColumnNameError::Missing))?;
        let name = bind_column_name(definition.name, database, table)
            .map_err(ColumnDeclarationError::Name)?;
        let ty = ColumnType::bind(definition.data_type, options)
            .map_err(|err| ColumnDeclarationError::Type(name, err))?;
        let collection_descriptor = if matches!(&ty, Some(ColumnType::Collection)) {
            Some(collection_definition::bind(definition.data_type)
                .map_err(|err| ColumnDeclarationError::Type(name, err))?)
        } else {
            None
        };
        let enum_set_members = match &ty {
            Some(ColumnType::Character(ty)) if matches!(ty.storage, CharacterStorage::Enum | CharacterStorage::Set) => {
                definition.data_type.enum_set_members().collect()
            }
            _ => Vec::new(),
        };
        let collation_override = match &ty {
            Some(ColumnType::Character(ty)) if ty.allows_column_collation() => definition.attributes
                .iter().rev().find(|attribute| attribute.kind() == NodeKind::Collation)
                .map(Node::as_text),
            _ => None,
        };
        let simple_scalar = matches!(&ty, Some(
            ColumnType::Integer(_) | ColumnType::Decimal(_) | ColumnType::Floating(_)
            | ColumnType::Temporal(_) | ColumnType::Bit(_)
        ));
        let nullability =
            if simple_scalar && definition.generation == sql_parser::ColumnGeneration::None {
                bind_nullability(name, definition.attributes)?
            } else {
                None
            };
        Ok(Self {
            name,
            ty,
            collation_override,
            collection_descriptor,
            enum_set_members,
            nullability,
        })
    }
}

fn bind_nullability<'a>(
    name: &'a [u8],
    attributes: &[Node],
) -> Result<Option<ColumnNullability>, ColumnDeclarationError<'a>> {
    let mut nullable = false;
    let mut required = false;
    for attr in attributes {
        match attr.kind() {
            NodeKind::Nullable => nullable = true,
            NodeKind::NotNull => required = true,
            _ => return Ok(None),
        }
    }
    let value = match (nullable, required) {
        (true, true) => return Err(ColumnDeclarationError::ConflictingNullability(name)),
        (true, false) => ColumnNullability::Nullable,
        (false, true) => ColumnNullability::Required,
        (false, false) => ColumnNullability::Implicit,
    };
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn binds_bit_columns_with_the_shared_width_and_ddl_errors() {
        let parsed = parse(
            b"CREATE TABLE t (a BIT, b BIT(0), c BIT(9), d BIT(64), e BIT(65), f BIT(18446744073709551616))",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX },
        )
        .unwrap_or_else(|_| panic!("invalid test SQL"));
        let table = parsed.root().create_table().unwrap();
        let bind = |node| ColumnDeclaration::bind(node, b"test", b"t", ColumnTypeOptions {
            enable_decimal_int: true,
            convert_real_to_decimal: false,
            mysql_compatible_dates: true,
            for_pl: false,
        });
        for (node, width) in table.elements.iter().zip([1, 1, 9, 64]) {
            let Ok(ColumnDeclaration { ty: Some(ColumnType::Bit(ty)), .. }) = bind(node) else {
                panic!("valid BIT declaration was rejected");
            };
            assert_eq!(ty.width(), width);
        }
        assert!(matches!(
            bind(&table.elements[4]),
            Err(ColumnDeclarationError::Type(b"e", ColumnTypeError::BitWidthTooLarge))
        ));
        assert!(matches!(
            bind(&table.elements[5]),
            Err(ColumnDeclarationError::Type(
                b"f", ColumnTypeError::InvalidParameter(b"18446744073709551616")
            ))
        ));
    }

    #[test]
    fn binds_decimal_columns_without_a_schema_adapter() {
        let parsed = parse(
            b"CREATE TABLE t (t.v DECIMAL(5,2), z DECIMAL(0,0) ZEROFILL NOT NULL)",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|_| panic!("invalid test SQL"));
        let table = parsed.root().create_table().unwrap();
        let bind = |node| {
            ColumnDeclaration::bind(node, b"test", b"t", ColumnTypeOptions {
                enable_decimal_int: true,
                convert_real_to_decimal: false,
                mysql_compatible_dates: true,
                for_pl: false,
            })
                .unwrap_or_else(|_| panic!("valid DECIMAL declaration was rejected"))
        };
        let first = bind(&table.elements[0]);
        assert_eq!(first.name, b"v");
        assert!(matches!(
            first.nullability,
            Some(ColumnNullability::Implicit)
        ));
        let Some(ColumnType::Decimal(first)) = first.ty else { panic!("expected decimal type") };
        assert_eq!((first.ty.precision(), first.ty.scale()), (5, 2));
        assert!(matches!(first.storage, DecimalStorage::DecimalInt));
        assert!(!first.zerofill);

        let second = bind(&table.elements[1]);
        assert_eq!(second.name, b"z");
        assert!(matches!(
            second.nullability,
            Some(ColumnNullability::Required)
        ));
        let Some(ColumnType::Decimal(second)) = second.ty else { panic!("expected decimal type") };
        assert_eq!((second.ty.precision(), second.ty.scale()), (10, 0));
        assert!(matches!(second.storage, DecimalStorage::Unsigned));
        assert!(second.zerofill);
    }
}
