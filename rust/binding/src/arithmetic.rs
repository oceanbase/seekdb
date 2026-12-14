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

use sql_types::{IntegerType::{Signed, Unsigned}, IntegerWidth::Bits64};
use parser::BinaryOperator;

use crate::types::{ColumnType, ScalarType};
use crate::{BoundParameter, BoundExpr, BindingContext};

use crate::types::BINARY_COLLATION;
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
                (ScalarType::Float64, -1, -1)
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
            _ => (ScalarType::Float64, -1, -1),
        };
        let ty = ColumnType {
            scalar,
            nullable,
            precision,
            scale,
            length: i32::from(precision),
            length_in_characters: false,
            collation: BINARY_COLLATION,
        };
        Some(BoundExpr::Arithmetic(Box::new(Self {
            operator,
            left,
            right,
            ty: Some(ty),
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
) -> Option<(ScalarType, i16, i16)> {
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
        (true, true) => ScalarType::Integer(Signed(Bits64)),
        (true, false) => ScalarType::Integer(Unsigned(Bits64)),
        (false, true) => ScalarType::Decimal,
        (false, false) => ScalarType::UnsignedDecimal,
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
        let Some(ty) = expression.scalar_type() else {
            return Some(Self {
                exact: None,
                floating: false,
                scale: -1,
                nullable: true,
            });
        };
        let integer = ty.scalar.integer().map(|ty| matches!(ty, Signed(_)));
        let exact = integer
            .or(match ty.scalar {
                ScalarType::Decimal | ScalarType::CompactDecimal => Some(true),
                ScalarType::UnsignedDecimal => Some(false),
                _ => None,
            })
            .map(|signed| ExactNumber {
                integer: integer.is_some(),
                signed,
                precision: ty.precision,
                scale: ty.scale,
            });
        let floating = matches!(
            ty.scalar,
            ScalarType::Float32 | ScalarType::Float64 | ScalarType::UnsignedFloat32 | ScalarType::UnsignedFloat64
        );
        if exact.is_some() || floating || ty.scalar == ScalarType::HexString
            || (matches!(
                expression,
                BoundExpr::Parameter(BoundParameter::Value { .. })
            ) && matches!(ty.scalar, ScalarType::Character | ScalarType::Varchar))
        {
            Some(Self {
                exact,
                floating,
                scale: ty.scale,
                nullable: ty.nullable,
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
