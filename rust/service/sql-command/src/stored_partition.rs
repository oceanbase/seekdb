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

use super::ffi::{
    CatalogStackBounds, PartitionOp as Op, PartitionProgram, PartitionProgramStatus as Status,
    PartitionStep, SqlTextMode,
};
use crate::partition_expression::{check, Check, Expression, Stage};
use crate::partition_keys::{stored_function_source, StoredFunctionKind};
use sql_parser::{
    BinaryOperator, LiteralKind, Node, NodeKind, ParseErrorKind, ParseMode, StackBounds,
    UnaryOperator,
};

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

fn compile(root: &Node, partition: bool) -> Result<Vec<PartitionStep>, Status> {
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
            .then(|| super::schema_scalar_forms::compile(node))
            .flatten()
        {
            let (term, operands) = form?;
            pending.push(Visit::Emit(term));
            pending.extend(operands.into_iter().rev().map(Visit::Input));
        } else if node.kind() == NodeKind::Parenthesized {
            pending.push(Visit::Input(
                sql_parser::expression::parenthesized_expression(node),
            ));
        } else if let Some(parts) = node.column_path() {
            let name = parts.last().ok_or(Status::InvalidExpression)?;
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
                LiteralKind::Placeholder => return Err(Status::InvalidExpression),
            };
            let operation = if literal.date_unit.is_empty() {
                operation
            } else {
                Op::DateUnit
            };
            let mut instruction = step(operation, 0, literal.integer, literal.text);
            if literal.kind == LiteralKind::Binary {
                instruction.value =
                    sql_parser::decode_binary_literal(literal.text, literal.binary_notation);
            }
            instruction.charset =
                if literal.kind == LiteralKind::NationalString && !literal.concatenated {
                    "utf8mb4".to_owned()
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
                _ => return Err(Status::InvalidExpression),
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
                _ => return Err(Status::InvalidExpression),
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
                        Expression::Builtin {
                            name: &name,
                            implicit_cast: false,
                        },
                    ) != Check::Accept
                {
                    return Err(Status::InvalidExpression);
                }
                if name == b"mod" && args.len() == 2 {
                    (step(Op::Modulo, 2, 0, &[]), args)
                } else {
                    (step(Op::Call, args.len(), 0, &name), args)
                }
            } else {
                return Err(Status::InvalidExpression);
            };
            pending.push(Visit::Emit(term));
            pending.extend(args.iter().rev().map(Visit::Input));
        }
    }
    Ok(result)
}

pub(super) fn compile_stored_partition(
    source: &[u8],
    explicit_key: bool,
    mode: SqlTextMode,
    bounds: CatalogStackBounds,
) -> PartitionProgram {
    let family = if explicit_key {
        StoredFunctionKind::ExplicitKey
    } else {
        StoredFunctionKind::Other
    };
    let result = stored_function_source(source, family, false)
        .map_err(|_| Status::OutOfMemory)
        .and_then(|sql| {
            let bounds = StackBounds {
                low: bounds.low,
                high: bounds.high,
            };
            let parsed = sql_parser::parse(&sql, mode.into(), ParseMode::Expression, bounds)
                .map_err(|error| {
                    if error.kind == ParseErrorKind::StackLimit {
                        Status::StackLimit
                    } else {
                        Status::Syntax
                    }
                })?;
            compile(parsed.root(), true)
        });
    match result {
        Ok(steps) => PartitionProgram {
            status: Status::Ok,
            steps,
        },
        Err(status) => PartitionProgram {
            status,
            steps: Vec::new(),
        },
    }
}

pub(super) fn compile_schema_column(
    source: &[u8],
    mode: SqlTextMode,
    bounds: CatalogStackBounds,
) -> PartitionProgram {
    let bounds = StackBounds {
        low: bounds.low,
        high: bounds.high,
    };
    let result = sql_parser::parse(source, mode.into(), ParseMode::Expression, bounds)
        .map_err(|error| {
            if error.kind == ParseErrorKind::StackLimit {
                Status::StackLimit
            } else {
                Status::Syntax
            }
        })
        .and_then(|parsed| compile(parsed.root(), false));
    match result {
        Ok(steps) => PartitionProgram {
            status: Status::Ok,
            steps,
        },
        Err(status) => PartitionProgram {
            status,
            steps: Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(sql: &[u8], key: bool) -> PartitionProgram {
        compile_stored_partition(
            sql,
            key,
            SqlTextMode {
                ansi_quotes: false,
                no_backslash_escapes: false,
                pipes_as_concat: false,
                high_not_precedence: false,
                real_as_float: false,
            },
            CatalogStackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
    }

    #[test]
    fn compiles_partition_inputs_and_arithmetic_in_evaluation_order() {
        let plan = program(b"year(created_at) * 100 + month(created_at)", false);
        assert!(plan.status == Status::Ok);
        assert_eq!(plan.steps.len(), 7);
        assert!(plan.steps[0].operation == Op::Column && plan.steps[0].value == b"created_at");
        assert!(plan.steps[1].operation == Op::Call && plan.steps[1].value == b"year");
        assert!(plan.steps[2].operation == Op::Integer && plan.steps[2].integer == 100);
        assert!(plan.steps[3].operation == Op::Multiply);
        assert!(plan.steps[5].operation == Op::Call && plan.steps[5].value == b"month");
        assert!(plan.steps[6].operation == Op::Add);
    }

    #[test]
    fn stored_generated_substring_keeps_column_and_offset() {
        let mode = SqlTextMode {
            ansi_quotes: false,
            no_backslash_escapes: false,
            pipes_as_concat: false,
            high_not_precedence: false,
            real_as_float: false,
        };
        let plan = compile_schema_column(
            b"substring(c1,2)",
            mode,
            CatalogStackBounds {
                low: 0,
                high: usize::MAX,
            },
        );
        assert!(plan.status == Status::Ok);
        assert_eq!(plan.steps.len(), 3);
        assert!(plan.steps[0].operation == Op::Column && plan.steps[0].value == b"c1");
        assert!(plan.steps[1].operation == Op::Integer && plan.steps[1].integer == 2);
        assert!(plan.steps[2].operation == Op::Call && plan.steps[2].value == b"substr");
    }

    #[test]
    fn compiles_explicit_key_columns_in_schema_order() {
        let plan = program(b"`tenant`, `bucket`", true);
        assert!(plan.status == Status::Ok);
        assert_eq!(plan.steps.len(), 3);
        assert_eq!(plan.steps[0].value, b"tenant");
        assert_eq!(plan.steps[1].value, b"bucket");
        assert!(plan.steps[2].operation == Op::Call && plan.steps[2].arity == 2);
    }
}
