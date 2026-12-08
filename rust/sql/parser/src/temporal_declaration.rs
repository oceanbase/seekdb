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
use sql_types::TemporalDeclaration;

/// Read the temporal type name and its numeric syntax for shared validation.
pub fn temporal_declaration<'a>(
    syntax: &TypeSyntax<'a>,
) -> Result<Option<TemporalDeclaration>, IntegerDeclarationError<'a>> {
    let make = match syntax.name {
        TypeName::Date => return Ok(Some(TemporalDeclaration::Date)),
        TypeName::Year => {
            if let Some(parameter) = syntax.parameters.first() {
                type_parameter_integer_part(parameter)?;
            }
            return Ok(Some(TemporalDeclaration::Year));
        }
        TypeName::DateTime => TemporalDeclaration::DateTime,
        TypeName::Time => TemporalDeclaration::Time,
        TypeName::Timestamp => TemporalDeclaration::Timestamp,
        _ => return Ok(None),
    };
    let precision = match syntax.parameters.first() {
        Some(parameter) => type_parameter_integer_part(parameter)?.unwrap_or(syntax.scale),
        None => syntax.scale,
    };
    Ok(Some(make(precision)))
}
