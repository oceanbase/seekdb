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

use crate::{FunctionCall, FunctionError};
use sql_types::{postgres::routines::NullBehavior, Oid, SqlType};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};
use values::ScalarValue;

/// A bound and catalog-validated call site. Argument types are the actual
/// declarations at this site, including expanded variadics and type modifiers.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CallDescription {
    pub function_oid: Oid,
    pub operator_oid: Option<Oid>,
    pub variadic_array: bool,
    pub argument_types: Box<[SqlType]>,
    pub return_type: SqlType,
    pub input_collation: Option<Oid>,
    pub null_behavior: NullBehavior,
}

pub(crate) type ScalarHandler = fn(&FunctionCall<'_>) -> Result<ScalarValue, FunctionError>;
pub(crate) type BinaryHandler =
    fn(&FunctionInfo, &ScalarValue, &ScalarValue) -> Result<ScalarValue, FunctionError>;

/// The catalog selects the calling convention. A binary handler can
/// borrow operands in separate slots and needs no execution services.
#[derive(Clone, Copy)]
pub(crate) enum ScalarFunction {
    General(ScalarHandler),
    Binary(BinaryHandler),
}

// A call site has one fixed implementation, so LIKE and regular expressions
// can use the same single-entry cache without embedding either engine in every call.
#[derive(Clone)]
pub(crate) enum CachedPattern {
    Regex(Arc<crate::builtins::regexp::Pattern>),
    Like(Arc<crate::builtins::like::LikePattern>),
}

/// The implementation address is process-local and has no SQL identity.
/// Only the catalog-derived description participates in equality and hashing.
#[derive(Clone)]
pub struct FunctionInfo {
    pub(crate) description: CallDescription,
    pub(crate) entry: ScalarFunction,
    pub(crate) implementation: sql_types::postgres::routines::Implementation,
    pub(crate) stored_input: bool,
    pub(crate) pattern: OnceLock<CachedPattern>,
}

#[cfg(any(test, feature = "test-support"))]
impl FunctionInfo {
    pub fn description(&self) -> &CallDescription {
        &self.description
    }
}

impl std::fmt::Debug for FunctionInfo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.description.fmt(formatter)
    }
}

impl PartialEq for FunctionInfo {
    fn eq(&self, other: &Self) -> bool {
        self.description == other.description && self.stored_input == other.stored_input
    }
}

impl Eq for FunctionInfo {}

impl Hash for FunctionInfo {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.description.hash(state)
    }
}

impl FunctionInfo {
    pub fn oid(&self) -> Oid { self.description.function_oid }

    /// The resolved call collation can differ from the declared collation
    /// of either argument, for example when comparing text to a literal.
    #[inline]
    pub fn input_collation(&self) -> Option<Oid> { self.description.input_collation }

    pub fn is_strict(&self) -> bool {
        self.description.null_behavior.is_strict()
    }

    pub fn comparison(&self) -> Option<sql_types::postgres::Comparison> {
        use sql_types::postgres::builtins::{operator, OperatorName};
        let op = operator(self.description.operator_oid?)?;
        let OperatorName::Comparison(kind) = op.name else { return None };
        (op.procedure.oid == self.oid()).then_some(kind)
    }

    pub fn is_comparison(&self) -> bool {
        self.comparison().is_some()
    }

    pub fn set_stored_input(&mut self) {
        self.stored_input = true;
    }

    /// Set-returning and OUT-parameter routines use the executor's row protocol.
    pub fn row_function(&self) -> Option<sql_types::postgres::routines::SessionFunction> {
        use sql_types::postgres::routines::{Implementation, SessionFunction};
        let Implementation::Session(function) = self.implementation else {
            return None;
        };
        if !function.returns_set() && function.output_fields().is_empty() {
            return None;
        }
        Some(match function {
            SessionFunction::GenerateSubscripts(_) => {
                SessionFunction::GenerateSubscripts(self.description.argument_types.first()?.base_type().oid())
            }
            SessionFunction::ExpandArray(_) => {
                SessionFunction::ExpandArray(self.description.argument_types.first()?.base_type().oid())
            }
            SessionFunction::Unnest(_) => {
                SessionFunction::Unnest(self.description.argument_types.first()?.base_type().oid())
            }
            _ => function,
        })
    }
}
