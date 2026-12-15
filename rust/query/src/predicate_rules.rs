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

use super::{BoundParameter, Comparison, ComparisonType, Expr, LogicalOperator, Predicate};
use ::types::LogicalType;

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
        ) => true,
        (
            Expr::Parameter(BoundParameter::Value { parameter_type: left, .. }),
            Expr::Parameter(BoundParameter::Value { parameter_type: right, .. }),
        ) if *left == ::types::LogicalType::NULL && *right == ::types::LogicalType::NULL => true,
        (Expr::Literal(left), Expr::Literal(right)) => {
            same_decimal_bound_type(&left.return_type, &right.return_type)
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

fn same_decimal_bound_type(left: &::types::LogicalType, right: &::types::LogicalType) -> bool {
    // Decimal comparisons do not depend on the scale of either constant.
    left.is_decimal() && right.is_decimal()
}

pub fn same_comparison_type(left: &LogicalType, right: &LogicalType) -> bool {
    // Only comparison-neutral modifiers (length and display width) may
    // differ. OID alone cannot distinguish native widths or temporal types.
    if left == right {
        return true;
    }
    ((left.is_char() && right.is_char())
        || (left.is_varchar() && right.is_varchar())
        || (left.is_fixed_binary() && right.is_fixed_binary())
        || (left.is_varbinary() && right.is_varbinary())
        || (left.is_decimal() && right.is_decimal())
        || (left.is_floating()
            && left.physical_type() == right.physical_type()
            && left.is_unsigned_float() == right.is_unsigned_float()))
        && left.oid() == right.oid()
        && left.collation_oid() == right.collation_oid()
        && left.scale() == right.scale()
}

#[cfg(test)]
mod tests {
    use super::same_comparison_type;
    use ::types::{Builtin, LogicalType};

    #[test]
    fn comparison_uses_the_sql_domain_even_when_the_buffer_is_identical() {
        let domains = [
            LogicalType::I8,
            LogicalType::I16,
            LogicalType::I24,
            LogicalType::I32,
            LogicalType::I64,
            Builtin::Bool.logical_type(),
            Builtin::Oid.logical_type(),
            Builtin::Regtype.logical_type(),
            LogicalType::TIME,
            LogicalType::DATETIME,
            LogicalType::TIMESTAMP,
            LogicalType::decimal(18, 0).unwrap(),
        ];
        for left in &domains {
            for right in &domains {
                assert_eq!(left.physical_type(), right.physical_type());
                assert_eq!(
                    same_comparison_type(left, right),
                    left == right,
                    "{left:?}, {right:?}"
                );
            }
        }
        assert!(same_comparison_type(
            &LogicalType::numeric(9, 2).unwrap(),
            &LogicalType::numeric(18, 2).unwrap()
        ));
        assert!(!same_comparison_type(
            &LogicalType::numeric(9, 2).unwrap(),
            &LogicalType::numeric(9, 3).unwrap()
        ));
        assert!(same_comparison_type(
            &Builtin::Varchar.declared(2).unwrap(),
            &Builtin::Varchar.declared(20).unwrap()
        ));
    }
}
