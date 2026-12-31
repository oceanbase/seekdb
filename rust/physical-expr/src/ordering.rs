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

//! Comparison selected once for values of a common SQL type.

use crate::{Error, EvalContext, PreparedComparison};
use sql_function::ordering::NativeComparison;
use sql_types::postgres::{routines::SessionFunction, Comparison};
use sql_types::{Oid, SqlType};
use values::{ScalarValue, Truth};

/// Bind native comparisons only when both operands share the same
/// declaration and collation. Catalog and user operators keep their identity.
pub(crate) enum BoundComparison {
    UserComparison(Oid),
    Catalog(std::sync::Arc<sql_function::FunctionInfo>),
    Native(Comparison, NativeComparison),
}

impl PreparedComparison {
    pub(crate) fn bind(self, left: &SqlType, right: &SqlType) -> BoundComparison {
        match self {
            Self::UserComparison(oid) => BoundComparison::UserComparison(oid),
            Self::Catalog(function) => BoundComparison::Catalog(function),
            Self::Native(operation, collation) => {
                BoundComparison::Native(operation, NativeComparison::bind(left, right, collation))
            }
        }
    }
}

impl BoundComparison {
    #[inline]
    pub(crate) fn test(
        &self,
        left: &ScalarValue,
        right: &ScalarValue,
        context: &EvalContext<'_>,
    ) -> Result<Truth, Error> {
        match self {
            Self::UserComparison(oid) => Ok(context
                .functions
                .services
                .call(
                    SessionFunction::UserComparison {
                        procedure: *oid,
                        operator: None,
                    },
                    &[left.clone(), right.clone()],
                )?
                .truth()?),
            Self::Catalog(function) => Ok(function
                .invoke(&[left.clone(), right.clone()], &context.functions)?
                .truth()?),
            Self::Native(operation, comparison) => {
                if left.is_null() || right.is_null() {
                    return Ok(if *operation == Comparison::NullSafeEq {
                        Truth::from(left.is_null() && right.is_null())
                    } else {
                        Truth::Unknown
                    });
                }
                let ordering = comparison.compare(left, right, &context.functions)?;
                Ok(Truth::from(operation.test(ordering)))
            }
        }
    }
}
