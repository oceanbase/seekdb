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

use parser::{type_parameter_integer_part, IntegerDeclarationError, TypeName, TypeSyntax};
use sql_types::{FloatingDeclarationError, FloatingType, FloatingWidth};

#[derive(Clone, Copy)]
pub struct FloatingDeclaration {
    width: FloatingWidth,
    pub unsigned: bool,
    pub precision: u64,
    pub scale: Option<u64>,
}

impl FloatingDeclaration {
    pub fn bind(self) -> Result<FloatingType, FloatingDeclarationError> {
        FloatingType::declare(self.width, self.unsigned, self.precision, self.scale)
    }
}

/// Read the declared accuracy before the caller selects a floating or decimal type.
pub fn floating_declaration<'a>(
    syntax: &TypeSyntax<'a>,
) -> Result<Option<FloatingDeclaration>, IntegerDeclarationError<'a>> {
    let width = match syntax.name {
        TypeName::Float => FloatingWidth::Single,
        TypeName::Double => FloatingWidth::Double,
        _ => return Ok(None),
    };
    let mut precision = syntax.precision;
    let mut scale = syntax.scale;
    for (index, parameter) in syntax.parameters.iter().enumerate() {
        if let Some(value) = type_parameter_integer_part(parameter)? {
            if index == 0 {
                precision = value;
            } else {
                scale = value;
            }
        }
    }
    Ok(Some(FloatingDeclaration {
        width,
        unsigned: syntax.is_unsigned || syntax.zerofill,
        precision,
        scale: syntax.has_scale.then_some(scale),
    }))
}
