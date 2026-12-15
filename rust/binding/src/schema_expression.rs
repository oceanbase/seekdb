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

mod scalar_forms;

use crate::partition_expression::{check, stored_function_source, Check, BoundExpr, Stage, StoredFunctionKind};
use parser::{
    BinaryOperator, LiteralKind, Node, NodeKind, ParseErrorKind, ParseMode, SqlMode, StackBounds,
    UnaryOperator,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    Column,
    Integer,
    Unsigned,
    Decimal,
    Double,
    String,
    NationalString,
    Binary,
    Null,
    Boolean,
    Date,
    Time,
    Timestamp,
    DateUnit,
    Tuple,
    Call,
    Add,
    Subtract,
    Multiply,
    IntegerDivide,
    Modulo,
    Positive,
    Negative,
    LogicalNot,
    BitwiseNot,
    Divide,
    BitOr,
    BitAnd,
    BitXor,
    ShiftLeft,
    ShiftRight,
    Concat,
    Equal,
    NullSafeEqual,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    LogicalAnd,
    LogicalOr,
    LogicalXor,
    SimpleCase,
    SearchedCase,
    Is,
    IsNot,
    CastSigned,
    CastUnsigned,
    CastDecimal,
    CastFloat,
    CastDouble,
    CastJson,
    CastDate,
    CastTime,
    CastDateTime,
    CastYear,
    CastChar,
    CastBinary,
    CastVarBinary,
}

#[derive(Default)]
pub(crate) struct SchemaCastType {
    pub(crate) length: i32,
    pub(crate) precision: i16,
    pub(crate) scale: i16,
}

pub(crate) struct PartitionStep {
    pub(crate) operation: Op,
    pub(crate) arity: usize,
    pub(crate) integer: u64,
    pub(crate) value: Vec<u8>,
    pub(crate) cast: SchemaCastType,
    pub(crate) charset: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Syntax,
    StackLimit,
    InvalidExpression,
    OutOfMemory,
}

fn step(operation: Op, arity: usize, integer: u64, value: &[u8]) -> PartitionStep {
    PartitionStep {
        operation,
        arity,
        integer,
        value: value.to_vec(),
        cast: Default::default(),
        charset: String::new(),
    }
}

enum Visit<'a> {
    Input(&'a Node),
    Emit(PartitionStep),
}

fn compile(root: &Node, partition: bool) -> Result<Vec<PartitionStep>, Error> {
    let mut pending = vec![Visit::Input(root)];
    let mut result = Vec::new();
    while let Some(visit) = pending.pop() {
        let node = match visit {
            Visit::Emit(step) => {
                result.push(step);
                continue;
            }
            Visit::Input(node) => node,
        };
        if let Some(form) = (!partition)
            .then(|| scalar_forms::compile(node))
            .flatten()
        {
            let (term, operands) = form?;
            pending.push(Visit::Emit(term));
            pending.extend(operands.into_iter().rev().map(Visit::Input));
        } else if node.kind() == NodeKind::Parenthesized {
            pending.push(Visit::Input(
                parser::expression::parenthesized_expression(node),
            ));
        } else if let Some(parts) = node.column_path() {
            let name = parts.last().ok_or(Error::InvalidExpression)?;
            result.push(step(Op::Column, 0, 0, name.as_text()));
        } else if let Some(literal) = node.literal() {
            let operation = match literal.kind {
                LiteralKind::Integer => Op::Integer,
                LiteralKind::Unsigned => Op::Unsigned,
                LiteralKind::Decimal => Op::Decimal,
                LiteralKind::Float => Op::Double,
                LiteralKind::String => Op::String,
                LiteralKind::NationalString => Op::NationalString,
                LiteralKind::Binary => Op::Binary,
                LiteralKind::Boolean => Op::Boolean,
                LiteralKind::Null => Op::Null,
                LiteralKind::Date => Op::Date,
                LiteralKind::Time => Op::Time,
                LiteralKind::Timestamp => Op::Timestamp,
                LiteralKind::Placeholder => return Err(Error::InvalidExpression),
            };
            let operation = if literal.date_unit.is_empty() {
                operation
            } else {
                Op::DateUnit
            };
            let mut instruction = step(operation, 0, literal.integer, literal.text);
            if literal.kind == LiteralKind::Binary {
                instruction.value =
                    parser::decode_binary_literal(literal.text, literal.binary_notation);
            }
            instruction.charset =
                if literal.kind == LiteralKind::NationalString && !literal.concatenated {
                    crate::types::NATIONAL_CHARSET.sql_name().to_owned()
                } else {
                    literal.charset.to_owned()
                };
            result.push(instruction);
        } else if let Some((operator, left, right)) = node.binary_expression() {
            let operation = match operator {
                BinaryOperator::Add => Op::Add,
                BinaryOperator::Subtract => Op::Subtract,
                BinaryOperator::Multiply => Op::Multiply,
                BinaryOperator::IntegerDivide => Op::IntegerDivide,
                BinaryOperator::Modulo => Op::Modulo,
                BinaryOperator::Divide if !partition => Op::Divide,
                BinaryOperator::BitOr if !partition => Op::BitOr,
                BinaryOperator::BitAnd if !partition => Op::BitAnd,
                BinaryOperator::BitXor if !partition => Op::BitXor,
                BinaryOperator::ShiftLeft if !partition => Op::ShiftLeft,
                BinaryOperator::ShiftRight if !partition => Op::ShiftRight,
                BinaryOperator::Concat if !partition => Op::Concat,
                BinaryOperator::Equal if !partition => Op::Equal,
                BinaryOperator::NullSafeEqual if !partition => Op::NullSafeEqual,
                BinaryOperator::NotEqual if !partition => Op::NotEqual,
                BinaryOperator::Less if !partition => Op::Less,
                BinaryOperator::LessEqual if !partition => Op::LessEqual,
                BinaryOperator::Greater if !partition => Op::Greater,
                BinaryOperator::GreaterEqual if !partition => Op::GreaterEqual,
                BinaryOperator::LogicalAnd if !partition => Op::LogicalAnd,
                BinaryOperator::LogicalOr if !partition => Op::LogicalOr,
                BinaryOperator::LogicalXor if !partition => Op::LogicalXor,
                _ => return Err(Error::InvalidExpression),
            };
            pending.push(Visit::Emit(step(operation, 2, 0, &[])));
            pending.push(Visit::Input(right));
            pending.push(Visit::Input(left));
        } else if let Some(unary) = node.as_unary() {
            let operation = match unary.operator() {
                UnaryOperator::Plus => Op::Positive,
                UnaryOperator::Minus => Op::Negative,
                UnaryOperator::LogicalNot if !partition => Op::LogicalNot,
                UnaryOperator::BitwiseNot if !partition => Op::BitwiseNot,
                _ => return Err(Error::InvalidExpression),
            };
            pending.push(Visit::Emit(step(operation, 1, 0, &[])));
            pending.push(Visit::Input(unary.operand()));
        } else {
            let (term, args) = if let Some(args) = node.row_expression() {
                (step(Op::Tuple, args.len(), 0, &[]), args)
            } else if let Some((name, args)) = node.unqualified_function() {
                let name = name.as_bytes().to_ascii_lowercase();
                if partition
                    && !matches!(
                        name.as_slice(),
                        b"partition_key" | b"partition_hash" | b"mod"
                    )
                    && check(
                        Stage::Functions,
                        BoundExpr::Builtin {
                            name: &name,
                            implicit_cast: false,
                        },
                    ) != Check::Accept
                {
                    return Err(Error::InvalidExpression);
                }
                if name == b"mod" && args.len() == 2 {
                    (step(Op::Modulo, 2, 0, &[]), args)
                } else {
                    (step(Op::Call, args.len(), 0, &name), args)
                }
            } else {
                return Err(Error::InvalidExpression);
            };
            pending.push(Visit::Emit(term));
            pending.extend(args.iter().rev().map(Visit::Input));
        }
    }
    Ok(result)
}

pub(crate) fn compile_stored_partition(
    source: &[u8],
    explicit_key: bool,
    mode: SqlMode,
    bounds: StackBounds,
) -> Result<Vec<PartitionStep>, Error> {
    let family = if explicit_key {
        StoredFunctionKind::ExplicitKey
    } else {
        StoredFunctionKind::Other
    };
    let sql = stored_function_source(source, family, false).map_err(|_| Error::OutOfMemory)?;
    compile_text(&sql, mode, bounds, true)
}

pub(crate) fn compile_schema_column(
    source: &[u8],
    mode: SqlMode,
    bounds: StackBounds,
) -> Result<Vec<PartitionStep>, Error> {
    compile_text(source, mode, bounds, false)
}

fn compile_text(
    source: &[u8],
    mode: SqlMode,
    bounds: StackBounds,
    partition: bool,
) -> Result<Vec<PartitionStep>, Error> {
    let parsed =
        parser::parse(source, mode, ParseMode::Expression, bounds).map_err(|error| {
            if error.kind == ParseErrorKind::StackLimit {
                Error::StackLimit
            } else {
                Error::Syntax
            }
        })?;
    compile(parsed.root(), partition)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(sql: &[u8], key: bool) -> Vec<PartitionStep> {
        compile_stored_partition(
            sql,
            key,
            SqlMode::default(),
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap()
    }

    #[test]
    fn compiles_partition_inputs_and_arithmetic_in_evaluation_order() {
        let plan = program(b"year(created_at) * 100 + month(created_at)", false);
        assert_eq!(plan.len(), 7);
        assert!(plan[0].operation == Op::Column && plan[0].value == b"created_at");
        assert!(plan[1].operation == Op::Call && plan[1].value == b"year");
        assert!(plan[2].operation == Op::Integer && plan[2].integer == 100);
        assert!(plan[3].operation == Op::Multiply);
        assert!(plan[5].operation == Op::Call && plan[5].value == b"month");
        assert!(plan[6].operation == Op::Add);
    }

    #[test]
    fn stored_generated_substring_keeps_column_and_offset() {
        let plan = compile_schema_column(
            b"substring(c1,2)",
            SqlMode::default(),
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap();
        assert_eq!(plan.len(), 3);
        assert!(plan[0].operation == Op::Column && plan[0].value == b"c1");
        assert!(plan[1].operation == Op::Integer && plan[1].integer == 2);
        assert!(plan[2].operation == Op::Call && plan[2].value == b"substr");
    }

    #[test]
    fn compiles_explicit_key_columns_in_schema_order() {
        let plan = program(b"`tenant`, `bucket`", true);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].value, b"tenant");
        assert_eq!(plan[1].value, b"bucket");
        assert!(plan[2].operation == Op::Call && plan[2].arity == 2);
    }
}
