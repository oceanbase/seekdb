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

use crate::{integer_declaration::saturating_decimal_prefix, NodeKind, TypeName, TypeSyntax};
use sql_types::{BinaryStringType, CharacterType};

#[derive(Clone, Copy)]
pub struct StringDeclaration {
    pub width: u32,
    pub fixed: bool,
    pub binary: bool,
}

impl StringDeclaration {
    /// Return the SQL declaration limit if the width exceeds it.
    pub fn exceeded_limit(self) -> Option<u32> {
        let limit = match (self.binary, self.fixed) {
            (false, true) => CharacterType::MAX_CHAR_WIDTH,
            (true, false) => BinaryStringType::MAX_VARBINARY_BYTES,
            _ => return None,
        };
        (self.width > limit).then_some(limit)
    }
}

/// Bind the character or byte width of a scalar string declaration.
pub fn bind_string_declaration(syntax: &TypeSyntax<'_>) -> Option<StringDeclaration> {
    let (fixed, binary) = match syntax.name {
        TypeName::Char => (true, false),
        TypeName::VarChar => (false, false),
        TypeName::Binary => (true, true),
        TypeName::VarBinary => (false, true),
        _ => return None,
    };
    Some(StringDeclaration {
        width: string_declaration_width(syntax, u64::from(fixed)),
        fixed,
        binary,
    })
}

/// Read an optional width using the catalog's string length representation.
pub fn string_declaration_width(syntax: &TypeSyntax<'_>, default: u64) -> u32 {
    let length = match syntax.parameters.first() {
        Some(parameter) if parameter.kind() == NodeKind::Number => {
            saturating_decimal_prefix(parameter.as_text())
        }
        Some(_) => syntax.length,
        None => default,
    };
    length.min(i32::MAX as u64) as u32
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
    fn stored_string_widths_truncate_fractional_parameters_and_preserve_limits() {
        for (spelling, expected) in [
            ("CHAR(2.9)", (2, true, false, None)),
            ("CHAR(257)", (257, true, false, Some(256))),
            ("BINARY(257)", (257, true, true, None)),
            ("VARBINARY(18446744073709551616)", (i32::MAX as u32, false, true, Some(65_535))),
        ] {
            let source = format!("BEGIN DECLARE v {spelling}; END");
            let parsed = parse(
                source.as_bytes(),
                SqlMode::default(),
                ParseMode::Routine,
                StackBounds { low: 0, high: usize::MAX },
            ).unwrap_or_else(|_| panic!("{spelling} should parse"));
            let ty = declaration_type(&block_declarations(parsed.root())[0]);
            let declaration = bind_string_declaration(&type_syntax(ty)).unwrap();
            assert_eq!(
                (declaration.width, declaration.fixed, declaration.binary, declaration.exceeded_limit()),
                expected,
            );
        }
    }
}
