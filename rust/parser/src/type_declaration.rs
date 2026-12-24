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

//! Decode type names and arguments into inputs for the shared SQL type rules.

use crate::{
    expression::integer_literal_value,
    saturating_decimal_prefix, type_parameter_integer_part, IntegerDeclarationError, Node,
    NodeKind, TypeName, TypeSyntax,
};
use sql_types::cast::{CastDeclaration, StringCastKind};
use sql_types::declaration::{FloatingDeclaration, IntegerDeclarationInput, StringDeclarationInput};

impl<'a> TypeSyntax<'a> {
    /// Read the declared integer type independently of its display width.
    pub fn integer_type(&self) -> Option<sql_types::IntegerWidth> {
        let width = match self.name {
            TypeName::TinyInteger | TypeName::Boolean => 8,
            TypeName::SmallInteger => 16,
            TypeName::MediumInteger => 24,
            TypeName::Integer => 32,
            TypeName::BigInteger | TypeName::Signed | TypeName::Unsigned => 64,
            _ => return None,
        };
        sql_types::IntegerWidth::from_integer_bits(
            width,
            self.is_unsigned || self.name == TypeName::Unsigned || self.zerofill,
        )
    }

    /// Only a declared boolean may use the one-byte boolean representation.
    /// Other integer declarations require a matching catalog type.
    pub fn integer_sql_type(&self) -> Option<sql_types::SqlType> {
        if self.name == TypeName::Boolean && !self.is_unsigned && !self.zerofill {
            Some(sql_types::Oid::BOOL.sql_type())
        } else {
            sql_types::SqlType::integer(self.integer_type()?)
        }
    }

    pub fn integer_declaration(
        &self,
    ) -> Result<Option<IntegerDeclarationInput>, IntegerDeclarationError<'a>> {
        let Some(integer_type) = self.integer_type() else {
            return Ok(None);
        };
        let mut length = self.length;
        for (index, parameter) in self.parameters.iter().enumerate() {
            if let Some(value) = type_parameter_integer_part(parameter)? {
                if index == 0 {
                    length = value;
                }
            }
        }
        Ok(Some(IntegerDeclarationInput {
            integer_type,
            length,
            boolean: self.name == TypeName::Boolean,
        }))
    }

    pub fn bit_width(&self) -> Result<u64, IntegerDeclarationError<'a>> {
        match self.parameters.first() {
            Some(parameter) => Ok(type_parameter_integer_part(parameter)?.unwrap_or(self.length)),
            None => Ok(1),
        }
    }

    pub fn floating_declaration(
        &self,
    ) -> Result<Option<FloatingDeclaration>, IntegerDeclarationError<'a>> {
        let width = match self.name {
            TypeName::Float => ::sql_types::Oid::FLOAT4.sql_type(),
            TypeName::Double => ::sql_types::Oid::FLOAT8.sql_type(),
            _ => return Ok(None),
        };
        let mut precision = self.precision;
        let mut scale = self.scale;
        for (index, parameter) in self.parameters.iter().enumerate() {
            if let Some(value) = type_parameter_integer_part(parameter)? {
                if index == 0 {
                    precision = value;
                } else {
                    scale = value;
                }
            }
        }
        Ok(Some(FloatingDeclaration::new(
            width,
            self.is_unsigned,
            self.zerofill,
            precision,
            self.has_scale.then_some(scale),
        )))
    }

    pub fn string_declaration(&self) -> Option<StringDeclarationInput> {
        let (fixed, binary) = match self.name {
            TypeName::Char => (true, false),
            TypeName::VarChar => (false, false),
            TypeName::Binary => (true, true),
            TypeName::VarBinary => (false, true),
            _ => return None,
        };
        Some(StringDeclarationInput {
            length: self.string_length(u64::from(fixed)),
            fixed,
            binary,
        })
    }

    pub fn string_length(&self, default: u64) -> u64 {
        match self.parameters.first() {
            Some(parameter) if parameter.kind() == NodeKind::Number => {
                saturating_decimal_prefix(parameter.as_text())
            }
            Some(_) => self.length,
            None => default,
        }
    }

    fn scalar_cast_declaration(&self) -> Option<(CastDeclaration, &'a [u8])> {
        if self.is_unsigned
            || self.zerofill
            || (matches!(self.name, TypeName::Float | TypeName::Double) && self.has_scale)
        {
            return None;
        }
        if matches!(self.name, TypeName::Char | TypeName::VarBinary) {
            let length = match self.parameters {
                [] => None,
                [parameter]
                    if matches!(
                        parameter.kind(),
                        NodeKind::Int | NodeKind::Uint | NodeKind::HiddenInt
                    ) =>
                {
                    Some(u32::try_from(integer_literal_value(parameter)).ok()?)
                }
                [parameter] if parameter.kind() == NodeKind::Number => {
                    let whole = std::str::from_utf8(parameter.as_text())
                        .ok()?
                        .split_once('.')?
                        .0;
                    Some(if whole.is_empty() {
                        0
                    } else {
                        whole.parse::<u32>().ok()?
                    })
                }
                _ => return None,
            };
            let kind = match self.name {
                TypeName::Char => StringCastKind::Char,
                _ => StringCastKind::BinaryOperator,
            };
            return Some((CastDeclaration::String { length, kind }, self.charset));
        }
        if self
            .parameters
            .iter()
            .any(|parameter| !matches!(parameter.kind(), NodeKind::Int | NodeKind::Uint))
        {
            return None;
        }
        let target = match self.name {
            TypeName::Signed => CastDeclaration::Integer(sql_types::IntegerWidth::I64),
            TypeName::Decimal => CastDeclaration::Decimal {
                precision: self.has_precision.then_some(self.precision),
                scale: self.has_scale.then_some(self.scale),
            },
            TypeName::Float => CastDeclaration::Float {
                precision: self.precision,
            },
            TypeName::Double => CastDeclaration::Double,
            _ => return None,
        };
        Some((target, &[]))
    }
}

impl Node {
    pub fn scalar_cast_declaration(&self) -> Option<(&Node, CastDeclaration, &[u8])> {
        let (operand, syntax) = self.cast_parts()?;
        let (target, charset) = syntax.scalar_cast_declaration()?;
        Some((operand, target, charset))
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        parse,
        ParseMode, SqlMode, StackBounds,
    };

    #[test]
    fn casts_without_catalog_types_have_no_scalar_target() {
        for target in [
            "DATE",
            "YEAR",
            "DATETIME(6)",
            "TIMESTAMP",
            "TIME",
            "JSON",
            "UNSIGNED",
            "BINARY(2)",
            "missing_type",
        ] {
            let sql = format!("SELECT CAST(1 AS {target})");
            let parsed = parse(
                sql.as_bytes(),
                SqlMode::default(),
                ParseMode::Sql,
                StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .unwrap_or_else(|_| panic!("failed to parse {sql}"));
            let cast = parsed
                .root()
                .as_query()
                .unwrap()
                .projections()
                .next()
                .unwrap()
                .expression()
                .0;
            assert!(cast.scalar_cast_declaration().is_none(), "{sql}");
        }
    }
}
