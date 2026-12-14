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

use super::{Error, Op, PartitionStep, SchemaCastType};
use parser::expression;
use sql_types::cast::{CastSyntax, StringCastKind, TemporalCastKind};
use parser::{Node, NodeKind};

pub(super) fn compile(node: &Node) -> Option<Result<(PartitionStep, Vec<&Node>), Error>> {
    let mut cast = SchemaCastType::default();
    let mut charset = String::new();
    let (operation, operands) = if let Some(case) = node.case_expression() {
        let mut inputs: Vec<_> = case.operand().into_iter().collect();
        let operation = if inputs.is_empty() { Op::SearchedCase } else { Op::SimpleCase };
        for (condition, value) in case.arms() {
            inputs.push(condition);
            inputs.push(value);
        }
        inputs.extend(case.otherwise());
        (operation, inputs)
    } else if node.kind() == NodeKind::Is {
        let op = if expression::predicate_negated(node) { Op::IsNot } else { Op::Is };
        (op, vec![expression::predicate_subject(node), expression::is_test(node)])
    } else if node.kind() == NodeKind::Cast {
        let Some((operand, declaration, encoding)) = node.scalar_cast_declaration() else {
            return Some(Err(Error::InvalidExpression));
        };
        let Some(target) = declaration.bind() else { return Some(Err(Error::InvalidExpression)) };
        let operation = match target {
            CastSyntax::Integer(id) if id.is_signed_integer() => Op::CastSigned,
            CastSyntax::Integer(_) => Op::CastUnsigned,
            CastSyntax::Decimal {
                precision, scale, ..
            } => {
                cast.precision = i16::from(precision);
                cast.scale = i16::from(scale);
                Op::CastDecimal
            }
            CastSyntax::Float { precision } => {
                cast.precision = i16::from(precision);
                cast.scale = -1;
                Op::CastFloat
            }
            CastSyntax::Double => {
                cast.precision = -1;
                cast.scale = -1;
                Op::CastDouble
            }
            CastSyntax::Json => Op::CastJson,
            CastSyntax::Temporal { kind, scale } => {
                cast.scale = scale;
                match kind {
                    TemporalCastKind::Date => Op::CastDate,
                    TemporalCastKind::Time => Op::CastTime,
                    TemporalCastKind::DateTime => Op::CastDateTime,
                    TemporalCastKind::Year => Op::CastYear,
                }
            }
            CastSyntax::String { length, kind } => {
                cast.length = length;
                charset = match std::str::from_utf8(encoding) {
                    Ok(s) => s.to_owned(),
                    Err(_) => return Some(Err(Error::InvalidExpression)),
                };
                match kind {
                    StringCastKind::Char => Op::CastChar,
                    StringCastKind::Binary => Op::CastBinary,
                    StringCastKind::BinaryOperator => Op::CastVarBinary,
                }
            }
        };
        (operation, vec![operand])
    } else {
        return None;
    };
    let step = PartitionStep { operation, arity: operands.len(), cast, integer: 0, value: vec![], charset };
    Some(Ok((step, operands)))
}
