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

use crate::scalar::ExpressionScope;
use parser::{Node, NodeKind};

use crate::scalar::OperandInput;
use crate::types::{ColumnType, ScalarType};
use crate::{BindError, BindingCatalog, ColumnScope, BoundExpr, Namespace, BindingContext};

pub use crate::bound::LambdaFunction;

pub(crate) struct LambdaInput<'sql> {
    function: LambdaFunction,
    definition: &'sql Node,
    body: OperandInput<'sql>,
    arrays: Vec<OperandInput<'sql>>,
}

impl<'sql> LambdaInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
        let (kind, definition, arrays) = node.array_lambda_call()?;
        let function = match kind {
            NodeKind::ArrayMap => LambdaFunction::Map,
            NodeKind::ArrayFilter => LambdaFunction::Filter,
            NodeKind::ArrayFirst => LambdaFunction::First,
            NodeKind::ArraySortBy => LambdaFunction::SortBy,
            _ => return None,
        };
        let (_, body) = definition.lambda_signature();
        Some(Self {
            function,
            definition,
            body: OperandInput::read_array_operand(body, context, depth + 1)?,
            arrays: arrays
                .iter()
                .map(|array| OperandInput::read_array_operand(array, context, depth + 1))
                .collect::<Option<_>>()?,
        })
    }

    pub(crate) fn operands(&self) -> impl Iterator<Item = &OperandInput<'sql>> {
        std::iter::once(&self.body).chain(&self.arrays)
    }

    pub(crate) fn references_column(&self) -> bool {
        self.definition.lambda_body_references_column()
            || self.arrays.iter().any(OperandInput::references_column)
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog<Error = E>,
    ) -> Result<Option<BoundExpr>, BindError<E>> {
        if self.definition.has_duplicate_lambda_parameters() {
            return Err(BindError::DuplicateLambdaParameter);
        }
        let locals = Namespace {
            lambda: Some(self.definition),
            ..*scope
        };
        let (parameters, _) = self.definition.lambda_signature();
        let body = self.body.bind(&locals, context, location, catalog);
        if parameters.len() != self.arrays.len() {
            return match body {
                Ok(Some(body)) if valid_body(&body, &locals) => Err(BindError::LambdaArgumentCount),
                _ => Ok(None),
            };
        }
        let Some(body) = body? else { return Ok(None) };
        if !valid_body(&body, &locals) {
            return Ok(None);
        }

        let mut operands = Vec::with_capacity(self.arrays.len() + 1);
        operands.push(body);
        // A nested call's array arguments are evaluated in the enclosing scope.
        for array in &self.arrays {
            let Some(value) = array.bind(scope, context, location, catalog)? else {
                return Ok(None);
            };
            if value.value_width() != 1 {
                return Ok(None);
            }
            operands.push(value);
        }
        let result_column_type = result_type(self.function, &operands);
        Ok(Some(BoundExpr::ArrayLambda {
            function: self.function,
            operands: operands.into_boxed_slice(),
            result_column_type,
        }))
    }
}

fn result_type(function: LambdaFunction, operands: &[BoundExpr]) -> Option<ColumnType> {
    let [body, first, ..] = operands else {
        return None;
    };
    if !operands[1..].iter().all(|input| {
        input.scalar_type().is_some_and(|input_type| {
            matches!(
                input_type.scalar,
                ScalarType::Array { .. } | ScalarType::DenseVector(_)
            )
        })
    }) {
        return None;
    }
    if function == LambdaFunction::Map {
        return crate::array::aggregate_type(body);
    }
    if crate::set::is_null_output(body) {
        return None;
    }
    if function == LambdaFunction::First {
        return crate::array::array_child_type(first);
    }
    first.scalar_type().map(|mut result_column_type| {
        result_column_type.nullable = true;
        result_column_type
    })
}

fn valid_body(body: &BoundExpr, scope: &Namespace<'_, '_>) -> bool {
    body.value_width() == 1
        && !matches!(
            body,
            BoundExpr::Subquery { .. }
                | BoundExpr::OuterOutput { .. }
                | BoundExpr::Quantified { .. }
        )
        && !body.has_aggregate(scope)
        && !body.has_window(scope)
}
