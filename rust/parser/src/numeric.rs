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

use crate::ast::{LiteralKind, UnaryOperator};
use crate::expression::{expression_literal, is_literal, parenthesized_expression, unary_operand, unary_operator};
use crate::node::{Kind, Node};

pub(crate) struct UnaryPath<'a> {
    operand: &'a Node,
}

pub(crate) struct UnaryStep<'a> {
    pub node: &'a Node,
    pub operator: Option<UnaryOperator>,
    pub operand: &'a Node,
}

impl<'a> UnaryPath<'a> {
    pub fn new(node: &'a Node) -> Self {
        Self { operand: node }
    }

    pub fn operand(&self) -> &'a Node {
        self.operand
    }
}

impl<'a> Iterator for UnaryPath<'a> {
    type Item = UnaryStep<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let node = self.operand;
        let (operator, operand) = match node.kind {
            Kind::Parenthesized => (None, parenthesized_expression(node)),
            Kind::Unary if matches!(unary_operator(node), UnaryOperator::Plus | UnaryOperator::Minus) => {
                (Some(unary_operator(node)), unary_operand(node))
            }
            _ => return None,
        };
        self.operand = operand;
        Some(UnaryStep { node, operator, operand })
    }
}

pub(crate) enum NegativeOperand<'a> {
    DirectLiteral(&'a Node),
    ParenthesizedUnsigned(&'a Node),
    Other,
}

pub(crate) fn negative_operand(mut operand: &Node) -> NegativeOperand<'_> {
    if is_literal(operand) {
        return NegativeOperand::DirectLiteral(operand);
    }
    while operand.kind == Kind::Parenthesized {
        operand = parenthesized_expression(operand);
    }
    if operand.kind == Kind::Uint {
        NegativeOperand::ParenthesizedUnsigned(operand)
    } else {
        NegativeOperand::Other
    }
}

pub(crate) fn negative_unsigned_kind(integer: u64) -> LiteralKind {
    if integer == 1 << 63 { LiteralKind::Integer } else { LiteralKind::Decimal }
}

impl Node {
    /// Return a single prefix operator without collapsing a chain of signs.
    pub fn numeric_prefix(&self) -> Option<(&'static str, &Self)> {
        let unary = self.unparenthesized().as_unary()?;
        let symbol = match unary.operator() {
            UnaryOperator::Plus => "+",
            UnaryOperator::Minus => "-",
            UnaryOperator::Absolute => "@",
            UnaryOperator::SquareRoot => "|/",
            UnaryOperator::CubeRoot => "||/",
            _ => return None,
        };
        Some((symbol, unary.operand()))
    }
}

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

pub(crate) fn resolve_unary(node: &Node) -> UnaryResolution<'_> {
    let mut operand = node;
    let mut last_sign = None;
    let mut negations = 0;
    for step in UnaryPath::new(node) {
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
    UnaryResolution::new(UnaryOperand::Resolve(operand), negations)
}

impl<'a> UnaryResolution<'a> {
    fn new(operand: UnaryOperand<'a>, negations: usize) -> Self {
        // The first two negations can expose signed overflow on an unsigned operand.
        let negations = if negations > 2 { 2 + negations % 2 } else { negations };
        Self { operand, negations }
    }
}
