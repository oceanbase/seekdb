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

use crate::{registry::ScalarEntry, CallDescription, FunctionInfo, FunctionRegistry};
use sql_types::{postgres::builtins::CASTS, Oid, SqlType};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrepareError {
    NoScalarEntry(Oid),
    ArgumentCount,
    ArgumentType(usize),
    ReturnType,
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid function call: {self:?}")
    }
}

impl std::error::Error for PrepareError {}

pub struct FunctionManager;

impl FunctionManager {
    pub fn prepare(description: CallDescription) -> Result<FunctionInfo, PrepareError> {
        let entry = FunctionRegistry::scalar(description.function_oid)?;
        entry.validate_layout(&description)?;
        Ok(FunctionInfo {
            entry: entry.function,
            implementation: entry.signature.implementation,
            stored_input: false,
            pattern: Default::default(),
            description,
        })
    }
}

impl ScalarEntry {
    fn validate_layout(&self, description: &CallDescription) -> Result<(), PrepareError> {
        let signature = &self.signature;
        let arguments = &description.argument_types;
        let variadic = description.operator_oid.is_none() && signature.variadic != Oid::INVALID;
        if description.variadic_array && (!variadic
            || arguments.len() != signature.args.len()
            || arguments.last().and_then(|ty| ty.base_type().array_element_oid()).is_none())
        {
            return Err(PrepareError::ArgumentCount);
        }
        if arguments.len() < signature.args.len()
            || (!variadic && arguments.len() != signature.args.len())
        {
            return Err(PrepareError::ArgumentCount);
        }
        let result = description.return_type.oid();
        // Multiple pg_cast edges can intentionally share a procedure. A
        // different source or result must match an entire approved pair.
        let shared_cast = arguments.first().is_some_and(|source| {
            signature.args[0] != Oid::ANY
                && (result != signature.result || source.oid() != signature.args[0])
                && CASTS.iter().any(|cast| {
                    cast.function == signature.oid
                        && cast.source == source.oid()
                        && cast.target == result
                })
        });
        let enum_type = signature.args.iter().zip(arguments.iter())
            .find(|(arg, _)| **arg == Oid::ANYENUM)
            .map(|(_, ty)| ty.base_type()).filter(|ty| ty.is_named_enum());
        if signature.oid == sql_types::postgres::builtins::procedure::UNNEST {
            if let Some(element) = arguments[0].record_element() {
                return if result == element || description.return_type.record_fields().is_some() {
                    Ok(())
                } else {
                    Err(PrepareError::ReturnType)
                };
            }
        }
        if signature.result == Oid::ANYENUM {
            if !description.return_type.is_named_enum() || enum_type.map(SqlType::oid) != Some(result) {
                return Err(PrepareError::ReturnType);
            }
        } else if signature.result == Oid::ANYARRAY && enum_type.is_some() {
            if description.return_type.array_element_oid() != enum_type.map(SqlType::oid) {
                return Err(PrepareError::ReturnType);
            }
        } else if signature.result == Oid::ANYCOMPATIBLEARRAY && !result.is_builtin() {
            let element = description.return_type.array_element_oid().ok_or(PrepareError::ReturnType)?;
            for (index, (argument, &declared)) in arguments.iter().zip(signature.args).enumerate() {
                let expected = match declared {
                    Oid::ANYCOMPATIBLEARRAY => result,
                    Oid::ANYCOMPATIBLE => element,
                    _ => declared,
                };
                if argument.oid() != expected { return Err(PrepareError::ArgumentType(index)); }
            }
            return Ok(());
        } else if signature.result == Oid::ANY_RANGE && description.return_type.range_subtype().is_some() {
            // Polymorphic range results retain the concrete catalog declaration.
        } else if !shared_cast && !matches_type(result, signature.result) {
            return Err(PrepareError::ReturnType);
        }
        for (index, argument) in arguments.iter().enumerate() {
            if shared_cast && index == 0 {
                continue;
            }
            let expected = if variadic && !description.variadic_array && index + 1 >= signature.args.len() {
                signature.variadic
            } else {
                signature.args[index]
            };
            if signature.oid == sql_types::postgres::builtins::procedure::UNNEST {
                if let Some(ty) = argument.base_type().record_element() {
                    if result == ty || (result == Oid::RECORD && description.return_type.record_fields().is_some()) {
                        continue;
                    }
                    return Err(PrepareError::ReturnType);
                }
            }
            if matches!(expected,Oid::ANY_RANGE | Oid::ANY_MULTIRANGE) && argument.base_type().range_subtype().is_some() {
                continue;
            }
            if expected == Oid::RECORD && argument.base_type().is_composite() {
                continue;
            }
            if expected == Oid::ANYCOMPATIBLEARRAY && signature.is_array_position()
                && !argument.oid().is_builtin()
            {
                let element = argument.array_element_oid().ok_or(PrepareError::ArgumentType(index))?;
                if arguments.get(1).map(SqlType::oid) != Some(element) {
                    return Err(PrepareError::ArgumentType(1));
                }
                continue;
            }
            if expected == Oid::ANYARRAY && signature.renders_array(argument.base_type()) {
                continue;
            }
            if expected == Oid::ANYARRAY && signature.compares_arrays()
                && !argument.oid().is_builtin() && argument.array_element_oid().is_some()
            {
                if arguments.iter().any(|other| other != argument) {
                    return Err(PrepareError::ArgumentType(index));
                }
                continue;
            }
            if expected == Oid::ANYENUM {
                if !argument.base_type().is_named_enum()
                    || enum_type.map(SqlType::oid) != Some(argument.base_type().oid())
                {
                    return Err(PrepareError::ArgumentType(index));
                }
                continue;
            }
            if !matches_type(argument.base_type().oid(), expected)
                && !(signature.comparison.is_some()
                    && comparison_layout(argument.base_type(), expected))
            {
                return Err(PrepareError::ArgumentType(index));
            }
        }
        Ok(())
    }
}

fn matches_type(actual: Oid, expected: Oid) -> bool {
    actual == expected
        || match expected {
            Oid::ANY | Oid::ANYELEMENT | Oid::ANYCOMPATIBLE => true,
            Oid::ANY_RANGE => actual.is_range(),
            Oid::ANY_MULTIRANGE => actual.is_multirange(),
            Oid::ANYARRAY | Oid::ANYCOMPATIBLEARRAY => actual.array_element().is_some(),
            Oid::ANYNONARRAY => actual.array_element().is_none(),
            _ => false,
        }
}

/// The predicate binder has already checked literal ranges and byte lengths.
fn comparison_layout(source: &SqlType, target: Oid) -> bool {
    match (source.oid(), target) {
        (Oid::VARCHAR, Oid::TEXT)
        | (
            Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY | Oid::REGCLASS | Oid::INT4,
            Oid::OID,
        )
        | (Oid::UNKNOWN | Oid::TEXT, Oid::CHAR | Oid::NAME) => true,
        // The physical representation of a string literal is a bounded
        // varchar, even when its logical declaration is text. The binder
        // has already checked the actual byte length of the literal.
        (Oid::VARCHAR, Oid::CHAR) => source.max_chars() == Some(1),
        (Oid::VARCHAR, Oid::NAME) => source
            .max_chars()
            .is_some_and(|width| width < target.len_bytes() as u32),
        _ => false,
    }
}
