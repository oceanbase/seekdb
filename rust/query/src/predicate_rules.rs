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

use super::{BoundParameter, ComparisonOperator, ComparisonType, Expr, LogicalOperator, Predicate};
use ::sql_types::{SqlType, Oid};

impl Predicate {
    pub fn membership(
        subject: Expr, mut values: Vec<Expr>, comparison_type: ComparisonType, operator: ComparisonOperator, negated: bool,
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
        operators: [crate::SubjectComparison; 2],
        negated: bool,
    ) -> Self {
        // Splitting static ranges can expose two indexable comparisons.
        // Keep computed subjects single-use and retain bound-local casts.
        if matches!(subject, Expr::Column(_))
            && operators.iter().all(|comparison| comparison.cast.is_none())
            && matching_constant_types(&lower, &upper)
        {
            let comparison = |operator, comparison_type, left, right| {
                Expr::Predicate(Box::new(Predicate::Compare {
                    operator,
                    comparison_type,
                    left,
                    right,
                }))
            };
            Predicate::Logical {
                operator: if negated { LogicalOperator::Or } else { LogicalOperator::And },
                operands: vec![
                    comparison(operators[0].operator, comparison_types[0], subject.clone(), lower),
                    comparison(operators[1].operator, comparison_types[1], subject, upper),
                ],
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
    match (left, right) {
        (Expr::Null, Expr::Null)
        | (
            Expr::Parameter(BoundParameter::Prepare { .. }),
            Expr::Parameter(BoundParameter::Prepare { .. }),
        ) => true,
        (
            Expr::Parameter(BoundParameter::Value { parameter_type: left, .. }),
            Expr::Parameter(BoundParameter::Value { parameter_type: right, .. }),
        ) if *left == ::sql_types::SqlType::NULL && *right == ::sql_types::SqlType::NULL => true,
        (Expr::Literal(left), Expr::Literal(right)) => {
            same_decimal_bound_type(&left.return_type, &right.return_type)
                || (left.form == super::LiteralForm::Double
                    && right.form == super::LiteralForm::Double)
        }
        (Expr::SignedInteger { .. }, Expr::SignedInteger { .. })
        | (Expr::UnsignedInteger { .. }, Expr::UnsignedInteger { .. })
        | (Expr::Boolean(_), Expr::Boolean(_))
        | (
            Expr::Parameter(BoundParameter::Value { .. }),
            Expr::Parameter(BoundParameter::Value { .. }),
        ) => left
            .operand_type()
            .zip(right.operand_type())
            .is_some_and(|(left, right)| {
                same_comparison_type(left, right) || same_decimal_bound_type(left, right)
            }),
        _ => false,
    }
}

fn same_decimal_bound_type(left: &::sql_types::SqlType, right: &::sql_types::SqlType) -> bool {
    // Decimal comparisons do not depend on the scale of either constant.
    left.is_decimal() && right.is_decimal()
}

pub fn same_comparison_type(left: &SqlType, right: &SqlType) -> bool {
    if left == right {
        return true;
    }
    // Character length and numeric precision may differ. Preserve collation,
    // scale and the full definition of non-scalar or catalog-defined types.
    if left.oid() != right.oid() || left.collation_oid() != right.collation_oid() {
        return false;
    }
    match left.oid() {
        Oid::VARCHAR | Oid::BPCHAR => true,
        Oid::BYTEA => left.is_varbinary() && right.is_varbinary(),
        Oid::NUMERIC => {
            left.numeric_spec().map(|spec| spec.scale)
                == right.numeric_spec().map(|spec| spec.scale)
        }
        _ => false,
    }
}
