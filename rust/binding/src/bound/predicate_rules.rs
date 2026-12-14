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

//! Logical rewrites after membership and range operands have been bound.

use super::{BoundParameter, Comparison, ComparisonType, BoundExpr, LogicalOperator, ParameterType, BoundPredicate};
use sql_types::column::{ColumnType, ScalarType};

impl BoundPredicate {
    pub fn membership(
        subject: BoundExpr, mut values: Vec<BoundExpr>, comparison_type: ComparisonType, negated: bool,
    ) -> Self {
        if values.len() == 1 {
            Self::Compare {
                operator: if negated {
                    Comparison::NotEqual
                } else {
                    Comparison::Equal
                },
                comparison_type,
                left: subject,
                right: values.pop().unwrap(),
            }
        } else {
            Self::Membership {
                subject,
                values,
                comparison_type,
                negated,
            }
        }
    }

    pub fn between(
        subject: BoundExpr,
        lower: BoundExpr,
        upper: BoundExpr,
        comparison_types: [ComparisonType; 2],
        negated: bool,
    ) -> Self {
        if matching_constant_types(&lower, &upper) {
            let comparison = |operator, comparison_type, left, right| {
                BoundExpr::Predicate(Box::new(BoundPredicate::Compare {
                    operator,
                    comparison_type,
                    left,
                    right,
                }))
            };
            let bounds = BoundPredicate::Logical {
                operator: LogicalOperator::And,
                operands: vec![
                    comparison(Comparison::GreaterEqual, comparison_types[0], subject.clone(), lower),
                    comparison(Comparison::LessEqual, comparison_types[1], subject, upper),
                ],
            };
            if negated {
                BoundPredicate::Not(BoundExpr::Predicate(Box::new(bounds)))
            } else {
                bounds
            }
        } else {
            BoundPredicate::Between {
                subject,
                lower,
                upper,
                comparison_types,
                negated,
            }
        }
    }
}

fn matching_constant_types(left: &BoundExpr, right: &BoundExpr) -> bool {
    fn folded_literal(value: &BoundExpr) -> &BoundExpr {
        if let BoundExpr::Negate(operand) = value {
            if matches!(operand.as_ref(), BoundExpr::Literal(literal)
                if matches!(literal.form, super::LiteralForm::Decimal | super::LiteralForm::Double))
            {
                return operand;
            }
        }
        value
    }
    match (folded_literal(left), folded_literal(right)) {
        (BoundExpr::Null, BoundExpr::Null)
        | (
            BoundExpr::Parameter(BoundParameter::Prepare { .. }),
            BoundExpr::Parameter(BoundParameter::Prepare { .. }),
        )
        | (
            BoundExpr::Parameter(BoundParameter::Value {
                parameter_type: ParameterType::Null,
                ..
            }),
            BoundExpr::Parameter(BoundParameter::Value {
                parameter_type: ParameterType::Null,
                ..
            }),
        ) => true,
        (BoundExpr::Literal(left), BoundExpr::Literal(right)) => {
            same_decimal_bound_type(left.column_type, right.column_type)
                || (left.form == super::LiteralForm::Double
                    && right.form == super::LiteralForm::Double)
        }
        (BoundExpr::TemporalLiteral(left), BoundExpr::TemporalLiteral(right)) => {
            left.kind == right.kind
        }
        (BoundExpr::SignedInteger { .. }, BoundExpr::SignedInteger { .. })
        | (BoundExpr::UnsignedInteger { .. }, BoundExpr::UnsignedInteger { .. })
        | (BoundExpr::Boolean(_), BoundExpr::Boolean(_))
        | (
            BoundExpr::Parameter(BoundParameter::Value {
                parameter_type: ParameterType::Scalar(_),
                ..
            }),
            BoundExpr::Parameter(BoundParameter::Value {
                parameter_type: ParameterType::Scalar(_),
                ..
            }),
        ) => left
            .scalar_type()
            .zip(right.scalar_type())
            .is_some_and(|(left, right)| {
                same_comparison_type(left, right) || same_decimal_bound_type(left, right)
            }),
        _ => false,
    }
}

fn same_decimal_bound_type(left: ColumnType, right: ColumnType) -> bool {
    // The decimal comparison type is independent of the scale of either constant.
    matches!(
        left.scalar,
        ScalarType::Decimal | ScalarType::CompactDecimal
    ) && left.scalar == right.scalar
        && left.collation == right.collation
}

pub fn same_comparison_type(left: ColumnType, right: ColumnType) -> bool {
    // Matching scalar kinds do not establish compatible ENUM or SET member lists.
    !left.scalar.is_enum_or_set()
        && left.scalar == right.scalar
        && left.collation == right.collation
        && left.scale == right.scale
        && left.length_in_characters == right.length_in_characters
}
