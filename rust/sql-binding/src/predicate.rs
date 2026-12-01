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

use sql_parser::{BinaryOperator, Node};

use crate::namespace::Namespace;
use crate::scalar::OperandInput;
use crate::types::{ColumnType, ScalarType};
use crate::{BindError, ColumnScope, Expression, ParameterFacts, QueryContext, ValueRef};

#[derive(Clone, Copy)]
pub enum Comparison {
    Equal,
    NullSafeEqual,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

pub enum Predicate {
    NullTest {
        operand: Expression,
        negated: bool,
    },
    Compare {
        operator: Comparison,
        left: Expression,
        right: Expression,
    },
}

enum PredicateInput<'sql> {
    NullTest {
        operand: OperandInput<'sql>,
        negated: bool,
    },
    Compare {
        operator: Comparison,
        left: OperandInput<'sql>,
        right: OperandInput<'sql>,
    },
}

#[derive(Default)]
pub(crate) struct Conditions<'sql>(Vec<PredicateInput<'sql>>);

impl<'sql> Conditions<'sql> {
    pub(crate) fn read(node: Option<&'sql Node>, context: QueryContext<'_>) -> Option<Self> {
        let mut conditions = Vec::new();
        let mut pending = Vec::new();
        pending.extend(node);
        while let Some(node) = pending.pop() {
            if let Some((subject, negated)) = node.null_test() {
                conditions.push(PredicateInput::NullTest {
                    operand: OperandInput::read(subject, context)?,
                    negated,
                });
            } else {
                let (operator, left, right) = node.binary_expression()?;
                let operator = match operator {
                    BinaryOperator::LogicalAnd => {
                        pending.push(right);
                        pending.push(left);
                        continue;
                    }
                    BinaryOperator::Equal => Comparison::Equal,
                    BinaryOperator::NullSafeEqual => Comparison::NullSafeEqual,
                    BinaryOperator::NotEqual => Comparison::NotEqual,
                    BinaryOperator::Less => Comparison::Less,
                    BinaryOperator::LessEqual => Comparison::LessEqual,
                    BinaryOperator::Greater => Comparison::Greater,
                    BinaryOperator::GreaterEqual => Comparison::GreaterEqual,
                    _ => return None,
                };
                conditions.push(PredicateInput::Compare {
                    operator,
                    left: OperandInput::read(left, context)?,
                    right: OperandInput::read(right, context)?,
                });
            }
        }
        Some(Self(conditions))
    }

    pub(crate) fn references_column(&self) -> bool {
        self.0.iter().any(|input| match input {
            PredicateInput::NullTest { operand, .. } => operand.references_column(),
            PredicateInput::Compare { left, right, .. } => {
                left.references_column() || right.references_column()
            }
        })
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, '_>,
        context: QueryContext<'_>,
        location: ColumnScope,
        parameters: &impl ParameterFacts,
    ) -> Result<Option<Vec<Predicate>>, BindError<E>> {
        let mut result = Vec::with_capacity(self.0.len());
        for input in &self.0 {
            let predicate = match input {
                PredicateInput::NullTest { operand, negated } => {
                    let Some(operand) = operand.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    Predicate::NullTest {
                        operand,
                        negated: *negated,
                    }
                }
                PredicateInput::Compare {
                    operator,
                    left,
                    right,
                } => {
                    let Some(left) = left.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    let Some(right) = right.bind(scope, context, location, parameters)? else {
                        return Ok(None);
                    };
                    if !comparable_expressions(left, right) {
                        return Ok(None);
                    }
                    Predicate::Compare {
                        operator: *operator,
                        left,
                        right,
                    }
                }
            };
            result.push(predicate);
        }
        Ok(Some(result))
    }
}

pub(crate) fn comparable_columns(left: ValueRef, right: ValueRef) -> bool {
    same_comparison_type(left.ty(), right.ty())
}

fn same_comparison_type(left: ColumnType, right: ColumnType) -> bool {
    left.scalar == right.scalar
        && left.collation == right.collation
        && left.scale == right.scale
        && left.length_in_characters == right.length_in_characters
}

fn comparable_expressions(left: Expression, right: Expression) -> bool {
    let (Some(left), Some(right)) = (left.scalar_type(), right.scalar_type()) else {
        return true;
    };
    same_comparison_type(left, right)
        || integer_signedness(left.scalar)
            .is_some_and(|signed| integer_signedness(right.scalar) == Some(signed))
}

fn integer_signedness(scalar: ScalarType) -> Option<bool> {
    match scalar {
        ScalarType::Signed8
        | ScalarType::Signed16
        | ScalarType::Signed24
        | ScalarType::Signed32
        | ScalarType::Signed64 => Some(true),
        ScalarType::Unsigned8
        | ScalarType::Unsigned16
        | ScalarType::Unsigned24
        | ScalarType::Unsigned32
        | ScalarType::Unsigned64 => Some(false),
        _ => None,
    }
}
