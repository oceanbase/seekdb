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

use super::ParameterEffects;
use crate::bridge::ffi::{LiteralKind, ParameterLoweringKind, UnaryOperator};
use crate::expression::expression_literal;
use crate::node::{Kind, Node};
use crate::numeric::{negative_operand, negative_unsigned_kind, NegativeOperand, UnaryPath};

pub enum UnaryOperand<'a> {
    Resolve(&'a Node),
    MinimumInteger(std::ops::Range<usize>),
    Literal {
        kind: LiteralKind,
        integer: u64,
        text: &'a [u8],
    },
}

pub struct UnaryResolution<'a> {
    pub operand: UnaryOperand<'a>,
    pub negations: usize,
}

pub fn resolve_unary<'a>(
    node: &'a Node,
    effects: Option<&ParameterEffects>,
) -> UnaryResolution<'a> {
    let mut operand = node;
    let mut last_sign = None;
    let mut negations = 0;
    for step in UnaryPath::new(node) {
        if !std::ptr::eq(step.node, node)
            && effects.is_some_and(|effects| {
                effects.binding(step.node).is_some()
                    || effects.lowering(step.node).is_some_and(|lowering| {
                        lowering.operation == ParameterLoweringKind::FoldUnaryExpression
                    })
            })
        {
            break;
        }
        if let Some(operator) = step.operator {
            last_sign = Some((step.node, operator, step.operand));
            negations += usize::from(operator == UnaryOperator::Minus);
        }
        operand = step.operand;
    }
    let negative = negative_operand(operand);
    let literal = match negative {
        NegativeOperand::DirectLiteral(literal) if literal.kind == Kind::Uint => Some(literal),
        NegativeOperand::ParenthesizedUnsigned(literal) => Some(literal),
        _ => None,
    };
    if let (Some((sign, UnaryOperator::Minus, sign_operand)), Some(literal)) = (last_sign, literal)
    {
        if !effects.is_some_and(|effects| {
            effects.binding(literal).is_some() || effects.lowering(literal).is_some()
        }) {
            let value = expression_literal(literal);
            let operand = if std::ptr::eq(sign_operand, literal) {
                if negative_unsigned_kind(value.integer) == LiteralKind::Integer {
                    negations -= 1;
                    UnaryOperand::MinimumInteger(sign.start..sign.end)
                } else {
                    UnaryOperand::Literal { kind: LiteralKind::Decimal, integer: 0, text: value.text }
                }
            } else {
                UnaryOperand::Literal { kind: LiteralKind::Unsigned, integer: value.integer, text: value.text }
            };
            return UnaryResolution::new(operand, negations);
        }
    }
    UnaryResolution::new(UnaryOperand::Resolve(operand), negations)
}

impl<'a> UnaryResolution<'a> {
    fn new(operand: UnaryOperand<'a>, negations: usize) -> Self {
        // The first two negations can expose signed overflow on an unsigned operand.
        let negations = if negations > 2 { 2 + negations % 2 } else { negations };
        Self { operand, negations }
    }
}
