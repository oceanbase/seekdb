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

use super::{BoundParameter, Comparison, ComparisonType, Expr, LogicalOperator, ParameterType, Predicate};
use sql_types::column::{ColumnType, ScalarType};

impl Predicate {
    pub fn membership(
        subject: Expr, mut values: Vec<Expr>, comparison_type: ComparisonType, operator: Comparison, negated: bool,
    ) -> Self {
        if values.len() == 1 {
            Self::Compare {
                operator,
                comparison_type,
                left: subject,
                right: values.pop().unwrap(),
            }
        } else {
            Self::Membership {
                subject,
                values,
                comparison_type,
                operator,
                negated,
            }
        }
    }

    pub fn between(
        subject: Expr,
        lower: Expr,
        upper: Expr,
        comparison_types: [ComparisonType; 2],
        operators: [Comparison; 2],
        negated: bool,
    ) -> Self {
        if matching_constant_types(&lower, &upper) {
            let comparison = |operator, comparison_type, left, right| {
                Expr::Predicate(Box::new(Predicate::Compare {
                    operator,
                    comparison_type,
                    left,
                    right,
                }))
            };
            let bounds = Predicate::Logical {
                operator: LogicalOperator::And,
                operands: vec![
                    comparison(operators[0], comparison_types[0], subject.clone(), lower),
                    comparison(operators[1], comparison_types[1], subject, upper),
                ],
            };
            if negated {
                Predicate::Not(Expr::Predicate(Box::new(bounds)))
            } else {
                bounds
            }
        } else {
            Predicate::Between {
                subject,
                lower,
                upper,
                comparison_types,
                operators,
                negated,
            }
        }
    }
}

fn matching_constant_types(left: &Expr, right: &Expr) -> bool {
    fn folded_literal(value: &Expr) -> &Expr {
        if let Expr::Negate(operand) = value {
            if matches!(operand.as_ref(), Expr::Literal(literal)
                if matches!(literal.form, super::LiteralForm::Decimal | super::LiteralForm::Double))
            {
                return operand;
            }
        }
        value
    }
    match (folded_literal(left), folded_literal(right)) {
        (Expr::Null, Expr::Null)
        | (
            Expr::Parameter(BoundParameter::Prepare { .. }),
            Expr::Parameter(BoundParameter::Prepare { .. }),
        )
        | (
            Expr::Parameter(BoundParameter::Value {
                ty: ParameterType::Null,
                ..
            }),
            Expr::Parameter(BoundParameter::Value {
                ty: ParameterType::Null,
                ..
            }),
        ) => true,
        (Expr::Literal(left), Expr::Literal(right)) => {
            same_decimal_bound_type(left.ty, right.ty)
                || (left.form == super::LiteralForm::Double
                    && right.form == super::LiteralForm::Double)
        }
        (Expr::TemporalLiteral(left), Expr::TemporalLiteral(right)) => {
            left.kind == right.kind
        }
        (Expr::SignedInteger { .. }, Expr::SignedInteger { .. })
        | (Expr::UnsignedInteger { .. }, Expr::UnsignedInteger { .. })
        | (Expr::Boolean(_), Expr::Boolean(_))
        | (
            Expr::Parameter(BoundParameter::Value {
                ty: ParameterType::Scalar(_),
                ..
            }),
            Expr::Parameter(BoundParameter::Value {
                ty: ParameterType::Scalar(_),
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
