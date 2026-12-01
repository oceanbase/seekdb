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

use sql_parser::{LiteralKind, Node};

use crate::namespace::{bind_column, Namespace};
use crate::types::{ColumnType, ScalarType};
use crate::{
    integral_literal_precision, ordinary_column_path, BindError, BoundParameter, ColumnScope,
    Expression, ParameterFacts, ParameterLookup, ParameterType, QueryContext,
};

const BINARY_COLLATION: u16 = 63;

#[derive(Clone, Copy)]
pub(crate) enum OperandInput<'sql> {
    Column(&'sql [Node]),
    Constant(Expression),
    Parameter(usize),
}

impl<'sql> OperandInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: QueryContext<'_>) -> Option<Self> {
        if let Some(literal) = node.literal() {
            if let Some(binding) = context
                .parameterization
                .and_then(|effects| effects.literal_binding(node))
            {
                Some(Self::Parameter(binding.parameter_index))
            } else if literal.kind == LiteralKind::Placeholder {
                Some(Self::Parameter(literal.integer as usize))
            } else if context
                .parameterization
                .is_some_and(|effects| effects.lowers_literal(node))
            {
                None
            } else {
                bind_literal(literal, context).map(Self::Constant)
            }
        } else {
            ordinary_column_path(node).map(Self::Column)
        }
    }

    pub(crate) fn references_column(self) -> bool {
        matches!(self, Self::Column(_))
    }

    pub(crate) fn bind<E>(
        self,
        scope: &Namespace<'_, '_>,
        context: QueryContext<'_>,
        location: ColumnScope,
        parameters: &impl ParameterFacts,
    ) -> Result<Option<Expression>, BindError<E>> {
        let value = match self {
            Self::Column(path) => Expression::Column(bind_column(path, scope, context, location)?),
            Self::Constant(value) => value,
            Self::Parameter(index) => {
                let parameter = match parameters.parameter(index) {
                    ParameterLookup::Prepare => BoundParameter::Prepare { index },
                    ParameterLookup::Value(ty) => BoundParameter::Value { index, ty },
                    ParameterLookup::Missing => return Err(BindError::MissingParameter),
                    ParameterLookup::Unsupported => return Ok(None),
                };
                Expression::Parameter(parameter)
            }
        };
        Ok(Some(value))
    }
}

impl Expression {
    pub(crate) fn scalar_type(self) -> Option<ColumnType> {
        let (scalar, length, precision) = match self {
            Self::Column(value) => return Some(value.ty()),
            Self::Parameter(BoundParameter::Value {
                ty: ParameterType::Scalar(ty),
                ..
            }) => return Some(ty),
            Self::SignedInteger {
                length, precision, ..
            } => (ScalarType::Signed64, length, precision),
            Self::UnsignedInteger {
                length, precision, ..
            } => (ScalarType::Unsigned64, length, precision),
            Self::Null | Self::Parameter(_) => return None,
        };
        Some(ColumnType {
            scalar,
            nullable: false,
            precision,
            scale: 0,
            length: i32::from(length),
            length_in_characters: false,
            collation: BINARY_COLLATION,
        })
    }
}

fn bind_literal(
    literal: sql_parser::ExpressionLiteral<'_>,
    context: QueryContext<'_>,
) -> Option<Expression> {
    if literal.hidden {
        return None;
    }
    match literal.kind {
        LiteralKind::Null if literal.integer == 0 => Some(Expression::Null),
        LiteralKind::Integer | LiteralKind::Unsigned => {
            let length = i16::try_from(literal.text.len()).ok()?;
            let precision = integral_literal_precision(length, context.decimal_integers, false, 0);
            if literal.kind == LiteralKind::Integer {
                Some(Expression::SignedInteger {
                    value: literal.integer as i64,
                    length,
                    precision,
                })
            } else {
                Some(Expression::UnsignedInteger {
                    value: literal.integer,
                    length,
                    precision,
                })
            }
        }
        _ => None,
    }
}
