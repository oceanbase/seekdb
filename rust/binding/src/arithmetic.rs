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

use parser::BinaryOperator;

use crate::types::LogicalTypeId;
use crate::{BoundParameter, BoundExpr, BindingContext};

const MAX_DECIMAL_PRECISION: i16 = 81;
const MAX_DECIMAL_SCALE: i16 = 30;

pub use crate::bound::ArithmeticOperator;

pub use crate::bound::Arithmetic;

pub(crate) trait BindArithmeticOperator: Sized {
    fn from_syntax(operator: BinaryOperator) -> Option<Self>;
    fn adjusts_literal_precision(self) -> bool;
}

impl BindArithmeticOperator for ArithmeticOperator {
    fn from_syntax(operator: BinaryOperator) -> Option<Self> {
        match operator {
            BinaryOperator::Add => Some(Self::Add),
            BinaryOperator::Subtract => Some(Self::Subtract),
            BinaryOperator::Multiply => Some(Self::Multiply),
            BinaryOperator::Divide => Some(Self::Divide),
            BinaryOperator::IntegerDivide => Some(Self::IntegerDivide),
            BinaryOperator::Modulo => Some(Self::Modulo),
            _ => None,
        }
    }

    fn adjusts_literal_precision(self) -> bool {
        matches!(self, Self::Add | Self::Subtract | Self::Divide)
    }
}

pub(crate) trait BindArithmetic: Sized {
    fn bind(
        operator: ArithmeticOperator,
        left: BoundExpr,
        right: BoundExpr,
        context: BindingContext<'_>,
    ) -> Option<BoundExpr>;
}

impl BindArithmetic for Arithmetic {
    fn bind(
        operator: ArithmeticOperator,
        left: BoundExpr,
        right: BoundExpr,
        context: BindingContext<'_>,
    ) -> Option<BoundExpr> {
        let lhs = ArithmeticOperand::from_expression(&left)?;
        let rhs = ArithmeticOperand::from_expression(&right)?;
        let nullable = lhs.nullable
            || rhs.nullable
            || matches!(
                operator,
                ArithmeticOperator::Divide
                    | ArithmeticOperator::IntegerDivide
                    | ArithmeticOperator::Modulo
            );
        let (scalar, precision, scale) = match (lhs.exact, rhs.exact) {
            (Some(left), Some(right)) => exact_result(operator, left, right, context)?,
            (None, Some(exact)) if matches!(left, BoundExpr::Null) => exact_result(operator, exact, exact, context)?,
            (Some(exact), None) if matches!(right, BoundExpr::Null) => exact_result(operator, exact, exact, context)?,
            _ if operator == ArithmeticOperator::Divide
                && (lhs.floating || rhs.floating)
                && (lhs.exact.is_some() || lhs.floating)
                && (rhs.exact.is_some() || rhs.floating)
                && (lhs.scale == -1 || rhs.scale == -1) =>
            {
                (LogicalTypeId::F64, -1, -1)
            }
            _ if matches!(
                operator,
                ArithmeticOperator::Divide
                    | ArithmeticOperator::IntegerDivide
                    | ArithmeticOperator::Modulo
            ) =>
            {
                return None
            }
            _ => (LogicalTypeId::F64, -1, -1),
        };
        let return_type = crate::types::number(scalar, precision, scale)?;
        Some(BoundExpr::Arithmetic(Box::new(Self {
            operator,
            left,
            right,
            nullable,
            precision,
            return_type: Some(return_type),
        })))
    }
}

#[derive(Clone, Copy)]
struct ExactNumber {
    integer: bool,
    signed: bool,
    precision: i16,
    scale: i16,
}

fn exact_result(
    operator: ArithmeticOperator,
    left: ExactNumber,
    right: ExactNumber,
    context: BindingContext<'_>,
) -> Option<(LogicalTypeId, i16, i16)> {
    use ArithmeticOperator::{Add, Divide, IntegerDivide, Modulo, Multiply, Subtract};
    // PostgreSQL integer division truncates towards zero. Keep the original
    // operator in the bound expression so codegen can apply its zero policy.
    let operator = match operator {
        Divide if left.integer && right.integer && left.signed && right.signed => IntegerDivide,
        other => other,
    };
    let integer =
        operator == IntegerDivide || (operator != Divide && left.integer && right.integer);
    let signed = match operator {
        IntegerDivide => left.signed && right.signed,
        Modulo => left.signed,
        Subtract if context.no_unsigned_subtraction => true,
        _ if integer => left.signed && right.signed,
        _ => left.signed || right.signed,
    };
    let scalar = match (integer, signed) {
        (true, true) => LogicalTypeId::I64,
        (true, false) => LogicalTypeId::U64,
        (false, _) => LogicalTypeId::Decimal,
    };
    let scale = match operator {
        IntegerDivide => 0,
        _ if left.scale < 0 || right.scale < 0 => -1,
        Add | Subtract | Modulo => left.scale.max(right.scale),
        Multiply => left
            .scale
            .saturating_add(right.scale)
            .min(MAX_DECIMAL_SCALE),
        Divide => left
            .scale
            .saturating_add(context.div_precision_increment)
            .min(MAX_DECIMAL_SCALE),
    };
    let precision = match operator {
        IntegerDivide => left.precision.max(0),
        _ if left.precision < 0 || right.precision < 0 || scale < 0 => -1,
        Modulo => left.precision.max(right.precision),
        Divide => left
            .precision
            .checked_add(right.scale)?
            .checked_add(context.div_precision_increment)?,
        Multiply => left.precision.checked_add(right.precision)?,
        Add | Subtract => (left.precision - left.scale)
            .max(right.precision - right.scale)
            .saturating_add(1 + scale)
            .min(MAX_DECIMAL_PRECISION),
    };
    Some((scalar, precision, scale))
}

struct ArithmeticOperand {
    exact: Option<ExactNumber>,
    floating: bool,
    scale: i16,
    nullable: bool,
}

impl ArithmeticOperand {
    fn from_expression(expression: &BoundExpr) -> Option<Self> {
        let Some(operand_type) = expression.operand_type() else {
            return Some(Self {
                exact: None,
                floating: false,
                scale: -1,
                nullable: true,
            });
        };
        let integer = operand_type
            .integer_id()
            .map(|integer_type| integer_type.is_signed_integer());
        let exact = integer
            .or(match operand_type.id() {
                LogicalTypeId::Decimal => Some(true),
                _ => None,
            })
            .map(|signed| ExactNumber {
                integer: integer.is_some(),
                signed,
                precision: expression.precision(),
                scale: operand_type.scale(),
            });
        let floating = matches!(
            operand_type.id(),
            LogicalTypeId::F32
                | LogicalTypeId::F64
                | LogicalTypeId::UnsignedF32
                | LogicalTypeId::UnsignedF64
        );
        if exact.is_some()
            || floating
            || operand_type.id() == LogicalTypeId::Varbinary
            || (matches!(
                expression,
                BoundExpr::Parameter(BoundParameter::Value { .. })
            ) && matches!(operand_type.id(), LogicalTypeId::Char | LogicalTypeId::Varchar))
        {
            Some(Self {
                exact,
                floating,
                scale: operand_type.scale(),
                nullable: expression.nullable(),
            })
        } else {
            None
        }
    }
}

pub(crate) trait NumericSigns: Sized {
    fn with_numeric_signs(self, negations: usize) -> Self;
}

impl NumericSigns for BoundExpr {
    fn with_numeric_signs(mut self, negations: usize) -> Self {
        if negations == 0 {
            return self;
        }
        if let Self::SignedInteger { value, precision, .. } = &mut self {
            if let Some(negative) = value.checked_neg() {
                if negations % 2 == 1 {
                    *value = negative;
                    *precision = precision.saturating_add(1);
                }
                return self;
            }
        }
        if matches!(&self, Self::Literal(literal) if matches!(literal.form, crate::LiteralForm::Decimal | crate::LiteralForm::Double)) {
            return if negations % 2 == 1 { Self::Negate(Box::new(self)) } else { self };
        }
        for _ in 0..negations {
            self = Self::Negate(Box::new(self));
        }
        self
    }
}

/// Infer the working precision separately from the scale exposed to a parent
/// operation. Division computes in groups of nine decimal digits.
pub fn decimal_calculation(
    operator: ArithmeticOperator,
    (left, left_scale): (&::types::LogicalType, u8),
    (right, right_scale): (&::types::LogicalType, u8),
    increment: u8,
) -> Option<(::types::LogicalType, u8)> {
    use ::types::LogicalType;
    use ArithmeticOperator::{Add, Divide, Multiply, Subtract};
    let (lp, ls) = left.decimal_parts()?;
    let (rp, rs) = right.decimal_parts()?;
    if left_scale > ls || right_scale > rs || increment > LogicalType::MAX_DECIMAL_SCALE {
        return None;
    }
    let (precision, scale, sql_scale) = match operator {
        Add | Subtract => {
            let scale = ls.max(rs);
            (
                (lp - ls).max(rp - rs) + 1 + scale,
                scale,
                left_scale.max(right_scale),
            )
        }
        Multiply => (lp + rp, ls + rs, left_scale + right_scale),
        Divide => {
            let aligned = |scale: u8| scale.div_ceil(9) * 9;
            let scale = (aligned(left_scale) + aligned(right_scale))
                .max(aligned(left_scale + right_scale + increment));
            (
                (lp - ls + rs + scale).max(1),
                scale,
                (left_scale + increment).min(LogicalType::MAX_DECIMAL_SCALE),
            )
        }
        _ => return None,
    };
    Some((LogicalType::decimal(precision, scale).ok()?, sql_scale))
}

#[cfg(test)]
mod decimal_tests {
    use super::{decimal_calculation, ArithmeticOperator::*};
    use ::types::LogicalType;

    #[test]
    fn nested_division_uses_sql_scale_and_retains_the_full_operand_value() {
        let operand = LogicalType::decimal(8, 2).unwrap();
        let x = (&operand, 2);
        let (inner, scale) = decimal_calculation(Divide, x, x, 4).unwrap();
        assert_eq!(scale, 6);
        assert_eq!(inner.decimal_parts(), Some((26, 18)));
        let (outer, sql_scale) = decimal_calculation(Divide, (&inner, scale), x, 4).unwrap();
        assert_eq!(sql_scale, 10);
        assert_eq!(outer.decimal_scale(), Some(18));
        let unit = LogicalType::decimal(1, 0).unwrap();
        let (product, inherited) =
            decimal_calculation(Multiply, (&inner, scale), (&unit, 0), 4).unwrap();
        assert_eq!(
            decimal_calculation(Divide, (&product, inherited), x, 4)
                .unwrap()
                .0
                .decimal_scale(),
            Some(18)
        );
        assert_eq!(
            decimal_calculation(Divide, x, (&inner, scale), 4)
                .unwrap()
                .0
                .decimal_precision(),
            Some(42)
        );
    }

    #[test]
    fn exact_addition_reserves_a_carry_and_rejects_oversized_results() {
        let x = LogicalType::decimal(4, 4).unwrap();
        let y = LogicalType::decimal(20, 0).unwrap();
        assert_eq!(
            decimal_calculation(Add, (&x, 4), (&y, 0), 0)
                .unwrap()
                .0
                .decimal_parts(),
            Some((25, 4))
        );
        for precision in [64, 65] {
            let x = LogicalType::decimal(precision, 0).unwrap();
            assert_eq!(
                decimal_calculation(Add, (&x, 0), (&y, 0), 0).is_some(),
                precision == 64
            );
        }
    }
}
