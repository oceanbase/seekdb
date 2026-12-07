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

use crate::{type_parameter_integer_part, IntegerDeclarationError, TypeName, TypeSyntax};
use sql_types::{FractionalSecondsPrecision, TemporalType};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TemporalDeclarationError<'a> {
    InvalidParameter(IntegerDeclarationError<'a>),
    FractionalPrecisionTooLarge(u64),
}

/// Bind the logical temporal type of a SQL declaration. The caller selects
/// storage and retains any context-specific presentation metadata.
pub fn bind_temporal_declaration<'a>(
    syntax: &TypeSyntax<'a>,
) -> Result<Option<TemporalType>, TemporalDeclarationError<'a>> {
    let with_precision = match syntax.name {
        TypeName::Date => return Ok(Some(TemporalType::Date)),
        TypeName::Year => {
            if let Some(parameter) = syntax.parameters.first() {
                type_parameter_integer_part(parameter)
                    .map_err(TemporalDeclarationError::InvalidParameter)?;
            }
            return Ok(Some(TemporalType::Year));
        }
        TypeName::DateTime => TemporalType::DateTime,
        TypeName::Time => TemporalType::Time,
        TypeName::Timestamp => TemporalType::Timestamp,
        _ => return Ok(None),
    };
    let precision = match syntax.parameters.first() {
        Some(parameter) => type_parameter_integer_part(parameter)
            .map_err(TemporalDeclarationError::InvalidParameter)?
            .unwrap_or(syntax.scale),
        None => syntax.scale,
    };
    let checked = FractionalSecondsPrecision::new(precision)
        .ok_or(TemporalDeclarationError::FractionalPrecisionTooLarge(precision))?;
    Ok(Some(with_precision(checked)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        expression::type_syntax,
        parse,
        routine::{block_declarations, declaration_type},
        ParseMode, SqlMode, StackBounds,
    };

    #[test]
    fn stored_sql_temporal_declarations_bind_logical_type_and_precision() {
        let precision = |digits| FractionalSecondsPrecision::new(digits).unwrap();
        for (declaration, expected) in [
            ("DATE", Ok(Some(TemporalType::Date))),
            ("YEAR(2)", Ok(Some(TemporalType::Year))),
            (
                "YEAR(18446744073709551616)",
                Err(TemporalDeclarationError::InvalidParameter(
                    IntegerDeclarationError::InvalidParameter(b"18446744073709551616"),
                )),
            ),
            ("TIME", Ok(Some(TemporalType::Time(precision(0))))),
            ("DATETIME(6)", Ok(Some(TemporalType::DateTime(precision(6))))),
            ("TIMESTAMP(3)", Ok(Some(TemporalType::Timestamp(precision(3))))),
            ("TIME(7)", Err(TemporalDeclarationError::FractionalPrecisionTooLarge(7))),
            ("DECIMAL(7,3)", Ok(None)),
        ] {
            let source = format!("BEGIN DECLARE v {declaration}; END");
            let parsed = parse(
                source.as_bytes(),
                SqlMode::default(),
                ParseMode::Routine,
                StackBounds { low: 0, high: usize::MAX },
            ).unwrap_or_else(|_| panic!("{declaration} should parse"));
            let declaration = &block_declarations(parsed.root())[0];
            assert_eq!(bind_temporal_declaration(&type_syntax(declaration_type(declaration))), expected);
        }
    }
}
