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
use sql_parser::{Node, NodeKind, TypeName};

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

pub enum ColumnTypeError<'a> {
    InvalidParameter(&'a [u8]),
    InvalidDeclaration(DeclarationError, u64, u64),
}

impl DecimalColumnType {
    pub fn bind(
        node: &Node,
        enable_decimal_int: bool,
        convert_real_to_decimal: bool,
    ) -> Result<Option<Self>, ColumnTypeError<'_>> {
        let Some(syntax) = node.declared_type() else { return Ok(None) };
        if syntax.name != TypeName::Decimal {
            return Ok(None);
        }
        let mut precision = if syntax.has_precision { syntax.precision } else { 10 };
        let mut scale = syntax.scale;
        for (parameter, value) in syntax.parameters.iter().zip([&mut precision, &mut scale]) {
            if parameter.kind() == NodeKind::Number {
                let text = parameter.as_text();
                let Some(point) = text.iter().position(|&byte| byte == b'.') else {
                    return Err(ColumnTypeError::InvalidParameter(text));
                };
                *value = text[..point].iter().fold(0u64, |n, &digit| {
                    n.saturating_mul(10).saturating_add(u64::from(digit - b'0'))
                });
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
        Ok(Some(Self { ty, storage, zerofill: syntax.zerofill }))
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
    let characters: usize = name.utf8_chunks()
        .map(|chunk| chunk.valid().chars().count() + chunk.invalid().len())
        .sum();
    if characters > MAX_CHARACTERS {
        return Err(ColumnNameError::TooLong(name));
    }
    Ok(name)
}
