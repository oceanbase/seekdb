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

use sql_decimal::{DecimalType, DeclarationError};
use sql_parser::{Node, NodeKind, TypeName, TypeSyntax};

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

#[derive(Clone, Copy)]
pub enum IntegerSize {
    Tiny,
    Small,
    Medium,
    Regular,
    Big,
}

pub struct IntegerColumnType {
    pub size: IntegerSize,
    pub unsigned: bool,
    pub display_width: i16,
    pub zerofill: bool,
}

pub enum ColumnType {
    Integer(IntegerColumnType),
    Decimal(DecimalColumnType),
}

pub const INTEGER_DISPLAY_WIDTH_LIMIT: i16 = 255;

pub enum ColumnTypeError<'a> {
    InvalidParameter(&'a [u8]),
    DisplayWidthTooLarge,
    InvalidDeclaration(DeclarationError, u64, u64),
}

fn integer_part(parameter: &Node) -> Result<Option<u64>, ColumnTypeError<'_>> {
    if parameter.kind() != NodeKind::Number {
        return Ok(None);
    }
    let text = parameter.as_text();
    let Some(point) = text.iter().position(|&byte| byte == b'.') else {
        return Err(ColumnTypeError::InvalidParameter(text));
    };
    Ok(Some(text[..point].iter().fold(0u64, |value, &digit| {
        value.saturating_mul(10).saturating_add(u64::from(digit - b'0'))
    })))
}

impl IntegerColumnType {
    pub fn bind(node: &Node) -> Result<Option<Self>, ColumnTypeError<'_>> {
        match node.declared_type() {
            Some(syntax) => Self::from_syntax(&syntax),
            None => Ok(None),
        }
    }

    fn from_syntax<'a>(syntax: &TypeSyntax<'a>) -> Result<Option<Self>, ColumnTypeError<'a>> {
        use IntegerSize::*;
        let size = match syntax.name {
            TypeName::TinyInteger | TypeName::Boolean => Tiny,
            TypeName::SmallInteger => Small,
            TypeName::MediumInteger => Medium,
            TypeName::Integer => Regular,
            TypeName::BigInteger | TypeName::Signed | TypeName::Unsigned => Big,
            _ => return Ok(None),
        };
        let unsigned = syntax.is_unsigned || syntax.zerofill || syntax.name == TypeName::Unsigned;
        let mut length = syntax.length;
        for (index, parameter) in syntax.parameters.iter().enumerate() {
            if let Some(value) = integer_part(parameter)? {
                if index == 0 {
                    length = value;
                }
            }
        }
        // The legacy accuracy stores integer display width as a signed 16-bit value.
        let declared_width = if syntax.name == TypeName::Boolean { 1 } else { length as i16 };
        let display_width = if declared_width > 0 {
            declared_width
        } else {
            match (size, unsigned) {
                (Tiny, false) => 4,
                (Tiny, true) => 3,
                (Small, false) => 6,
                (Small, true) => 5,
                (Medium, false) => 9,
                (Medium, true) => 8,
                (Regular, false) => 11,
                (Regular, true) => 10,
                (Big, _) => 20,
            }
        };
        if display_width > INTEGER_DISPLAY_WIDTH_LIMIT {
            return Err(ColumnTypeError::DisplayWidthTooLarge);
        }
        Ok(Some(Self { size, unsigned, display_width, zerofill: syntax.zerofill }))
    }
}

impl DecimalColumnType {
    fn from_syntax<'a>(
        syntax: &TypeSyntax<'a>,
        enable_decimal_int: bool,
        convert_real_to_decimal: bool,
    ) -> Result<Option<Self>, ColumnTypeError<'a>> {
        if syntax.name != TypeName::Decimal {
            return Ok(None);
        }
        let mut precision = if syntax.has_precision {
            syntax.precision
        } else {
            10
        };
        let mut scale = syntax.scale;
        for (parameter, value) in syntax.parameters.iter().zip([&mut precision, &mut scale]) {
            if let Some(integer) = integer_part(parameter)? {
                *value = integer;
            }
        }
        let ty = DecimalType::declare(precision, scale)
            .map_err(|err| ColumnTypeError::InvalidDeclaration(err, precision, scale))?;
        let storage = if syntax.is_unsigned || syntax.zerofill {
            DecimalStorage::Unsigned
        } else if enable_decimal_int && !convert_real_to_decimal {
            DecimalStorage::DecimalInt
        } else {
            DecimalStorage::Signed
        };
        Ok(Some(Self {
            ty,
            storage,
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

pub struct ColumnDeclaration<'a> {
    pub name: &'a [u8],
    pub ty: Option<ColumnType>,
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
        enable_decimal_int: bool,
        convert_real_to_decimal: bool,
    ) -> Result<Self, ColumnDeclarationError<'a>> {
        let definition = node
            .as_column_definition()
            .ok_or(ColumnDeclarationError::Name(ColumnNameError::Missing))?;
        let name = bind_column_name(definition.name, database, table)
            .map_err(ColumnDeclarationError::Name)?;
        let ty = match definition.data_type.declared_type() {
            Some(syntax) => {
                let result = if syntax.name == TypeName::Decimal {
                    DecimalColumnType::from_syntax(&syntax, enable_decimal_int, convert_real_to_decimal)
                        .map(|ty| ty.map(ColumnType::Decimal))
                } else {
                    IntegerColumnType::from_syntax(&syntax).map(|ty| ty.map(ColumnType::Integer))
                };
                result.map_err(|err| ColumnDeclarationError::Type(name, err))?
            }
            None => None,
        };
        let nullability =
            if ty.is_some() && definition.generation == sql_parser::ColumnGeneration::None {
                bind_nullability(name, definition.attributes)?
            } else {
                None
            };
        Ok(Self {
            name,
            ty,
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
            ColumnDeclaration::bind(node, b"test", b"t", true, false)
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
