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

//! Lower bound single-table expressions into the shared Rust evaluator.

use std::sync::Arc;

use scalar::{
    BinaryOp, Comparison, Decimal, DivisionByZero, Node, NodeId, OverflowPolicy, Program, Truth, Value,
};
use sql_types::{CollationCoercibility, IntegerType, IntegerWidth, SqlType, TextCollation, TextType};

use bound_statement::{
    ArithmeticOperator, BoundLiteral, BoundParameter, Comparison as BoundComparison, ComparisonType, ConcatSyntax, Expression, ExpressionType, LiteralForm, LogicalOperator,
    Predicate, RelationId, ValueRef,
};
use sql_types::column::{ScalarType, BINARY_COLLATION, UTF8MB4_GENERAL_CI};
use sql_types::expression::{NumericFunction, StringEditFunction, StringLengthKind};

#[derive(Debug)]
pub enum ProgramError {
    Unsupported,
    Evaluation(scalar::Error),
}

impl From<scalar::Error> for ProgramError {
    fn from(value: scalar::Error) -> Self {
        Self::Evaluation(value)
    }
}

pub struct Lowering<'a> {
    columns: &'a [u64],
    right_columns: &'a [u64],
    nodes: Vec<Node>,
}

impl<'a> Lowering<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(columns, &[])
    }

    pub fn join(columns: &'a [u64], right_columns: &'a [u64]) -> Self {
        Self {
            columns,
            right_columns,
            nodes: Vec::new(),
        }
    }

    pub fn finish(self) -> Result<Program, ProgramError> {
        Ok(Program::prepare(self.nodes)?)
    }

    fn push(&mut self, node: Node) -> NodeId {
        let id = self.nodes.len();
        self.nodes.push(node);
        id
    }

    pub fn expression(&mut self, expression: &Expression) -> Result<NodeId, ProgramError> {
        let node = match expression {
            Expression::Null => Node::Constant(Value::Null),
            Expression::Parameter(BoundParameter::Prepare { index, expected }) =>
                Node::Parameter { slot: *index, expected: *expected },
            Expression::Parameter(BoundParameter::Value { index, .. }) =>
                Node::Parameter { slot: *index, expected: None },
            Expression::Boolean(value) => Node::Constant(Truth::from(*value).into()),
            Expression::SignedInteger { value, .. } => Node::Constant(Value::Signed(*value)),
            Expression::UnsignedInteger { value, .. } => Node::Constant(Value::Unsigned(*value)),
            Expression::Literal(literal)
                if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) =>
            {
                let bytes: Arc<[u8]> = Arc::from(literal.bytes.as_ref());
                let value = match literal.ty.collation {
                    BINARY_COLLATION => Value::Binary(bytes),
                    UTF8MB4_GENERAL_CI if literal.form == LiteralForm::Text => Value::Text(
                        bytes,
                        TextType::utf8mb4(
                            TextCollation::Utf8mb4GeneralCi,
                            CollationCoercibility::Coercible,
                        ),
                    ),
                    _ => return Err(ProgramError::Unsupported),
                };
                Node::Constant(value)
            }
            Expression::Literal(literal) if literal.form == LiteralForm::Decimal => {
                decimal_literal(literal, false)?
            }
            Expression::Column(ValueRef::Column(column)) => {
                let (ids, offset) = match column.relation {
                    RelationId(0) => (self.columns, 0),
                    RelationId(1) => (self.right_columns, self.columns.len()),
                    _ => return Err(ProgramError::Unsupported),
                };
                let index = ids
                    .iter()
                    .position(|&id| id == column.id)
                    .ok_or(ProgramError::Unsupported)?;
                Node::Input(offset + index)
            }
            Expression::Arithmetic(operation)
                if operation.ty.is_some_and(|ty| {
                    matches!(ty.scalar, ScalarType::Integer(IntegerType::Signed(_)))
                }) =>
            {
                let operator = match operation.operator {
                    ArithmeticOperator::Add => BinaryOp::AddSigned,
                    ArithmeticOperator::Subtract => BinaryOp::SubSigned,
                    ArithmeticOperator::Multiply => BinaryOp::MulSigned,
                    ArithmeticOperator::IntegerDivide => BinaryOp::DivSigned(DivisionByZero::Null),
                    ArithmeticOperator::Modulo => BinaryOp::ModSigned(DivisionByZero::Null),
                    _ => return Err(ProgramError::Unsupported),
                };
                let left = self.expression(&operation.left)?;
                let right = self.expression(&operation.right)?;
                Node::Binary(operator, left, right)
            }
            Expression::Negate(operand) => match operand.as_ref() {
                Expression::Literal(literal) if literal.form == LiteralForm::Decimal => {
                    decimal_literal(literal, true)?
                }
                _ => {
                    let zero = self.push(Node::Constant(Value::Signed(0)));
                    let operand = self.expression(operand)?;
                    Node::Binary(BinaryOp::SubSigned, zero, operand)
                }
            },
            Expression::Numeric { function: NumericFunction::Abs, operands, .. } => {
                let [input] = operands.as_ref() else { return Err(ProgramError::Unsupported) };
                Node::Absolute { input: self.expression(input)?, result: resolved_type(expression)? }
            }
            Expression::Round { operands, .. } => {
                let (input, places) = match operands.as_ref() {
                    [input] => (input, None),
                    [input, places] => (input, Some(self.integer_operand(places)?)),
                    _ => return Err(ProgramError::Unsupported),
                };
                Node::Round { input: self.expression(input)?, places, result: resolved_type(expression)? }
            }
            Expression::Collate { value, .. } => {
                let (Some(target), _) = string_type(expression)? else { return Err(ProgramError::Unsupported) };
                Node::ToUtf8Text { input: self.expression(value)?, target }
            }
            Expression::StringEdit { function: StringEditFunction::Substring, operands, .. } => {
                let (input, position, length) = match operands.as_ref() {
                    [input, position] => (input, position, None),
                    [input, position, length] => (input, position, Some(self.integer_operand(length)?)),
                    _ => return Err(ProgramError::Unsupported),
                };
                let (text_type, _) = string_type(expression)?;
                Node::Substring {
                    input: self.string_operand(input, text_type)?,
                    position: self.integer_operand(position)?,
                    length,
                    text_type,
                }
            }
            Expression::Concat { syntax: ConcatSyntax::Function(_), operands, .. } => {
                let (text_type, max_bytes) = string_type(expression)?;
                let inputs = operands.iter().map(|input| self.string_operand(input, text_type))
                    .collect::<Result<_, _>>()?;
                Node::Concat { inputs, text_type, max_bytes }
            }
            Expression::StringLength { kind, operands, .. } => {
                let [operand] = operands.as_ref() else { return Err(ProgramError::Unsupported) };
                match kind {
                    StringLengthKind::Bytes => Node::ByteLength(self.expression(operand)?),
                    StringLengthKind::Characters => Node::CharacterLength(self.expression(operand)?),
                    StringLengthKind::Bits => return Err(ProgramError::Unsupported),
                }
            }
            Expression::Predicate(predicate) => return self.predicate(predicate),
            _ => return Err(ProgramError::Unsupported),
        };
        Ok(self.push(node))
    }

    fn integer_operand(&mut self, operand: &Expression) -> Result<NodeId, ProgramError> {
        self.assignment(operand, SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)))
    }

    fn string_operand(
        &mut self, operand: &Expression, target: Option<TextType>,
    ) -> Result<NodeId, ProgramError> {
        let input = self.expression(operand)?;
        let node = match target {
            Some(target) => Node::ToUtf8Text { input, target },
            None => Node::ToBinary(input),
        };
        Ok(self.push(node))
    }

    pub fn predicate(&mut self, predicate: &Predicate) -> Result<NodeId, ProgramError> {
        let node = match predicate {
            Predicate::Compare {
                operator,
                comparison_type,
                left,
                right,
            } => {
                let operator = match operator {
                    BoundComparison::Equal => Comparison::Eq,
                    BoundComparison::NullSafeEqual => Comparison::NullSafeEq,
                    BoundComparison::NotEqual => Comparison::Ne,
                    BoundComparison::Less => Comparison::Lt,
                    BoundComparison::LessEqual => Comparison::Le,
                    BoundComparison::Greater => Comparison::Gt,
                    BoundComparison::GreaterEqual => Comparison::Ge,
                };
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                let operation = match comparison_type {
                    ComparisonType::Value => BinaryOp::Compare(operator),
                    ComparisonType::Text(collation) => BinaryOp::CompareText(operator, *collation),
                };
                Node::Binary(operation, left, right)
            }
            Predicate::Between { subject, lower, upper, comparison_types, negated } => Node::Between {
                input: self.expression(subject)?,
                lower: self.expression(lower)?,
                upper: self.expression(upper)?,
                collations: comparison_types.map(ComparisonType::collation),
                fixed_scales: [None, None],
                negated: *negated,
            },
            Predicate::NullTest { operand, negated } => {
                let input = self.expression(operand)?;
                if *negated {
                    Node::IsNotNull(input)
                } else {
                    Node::IsNull(input)
                }
            }
            Predicate::Logical { operator, operands } => {
                let inputs = operands
                    .iter()
                    .map(|operand| self.expression(operand))
                    .collect::<Result<_, _>>()?;
                match operator {
                    LogicalOperator::And => Node::And(inputs),
                    LogicalOperator::Or => Node::Or(inputs),
                    LogicalOperator::Xor => Node::Xor(inputs),
                }
            }
            Predicate::Not(expression) => Node::Not(self.expression(expression)?),
            Predicate::Truth(expression) => Node::Truth(self.expression(expression)?),
            _ => return Err(ProgramError::Unsupported),
        };
        Ok(self.push(node))
    }

    pub fn assignment(
        &mut self,
        expression: &Expression,
        target: SqlType,
    ) -> Result<NodeId, ProgramError> {
        let input = self.expression(expression)?;
        self.assign_input(input, target)
    }

    pub(crate) fn constant_assignment(
        &mut self,
        value: Value,
        target: SqlType,
    ) -> Result<NodeId, ProgramError> {
        let input = self.push(Node::Constant(value));
        self.assign_input(input, target)
    }

    fn assign_input(&mut self, mut input: NodeId, target: SqlType) -> Result<NodeId, ProgramError> {
        if matches!(target, SqlType::Varbinary(_)) {
            input = self.push(Node::ToBinary(input));
        }
        let assignment = Node::assignment(input, target, OverflowPolicy::Error)
            .ok_or(ProgramError::Unsupported)?;
        Ok(self.push(assignment))
    }
}

fn resolved_type(expression: &Expression) -> Result<SqlType, ProgramError> {
    match expression.result_type() {
        ExpressionType::Resolved { ty, .. } => Ok(ty),
        _ => Err(ProgramError::Unsupported),
    }
}

fn string_type(expression: &Expression) -> Result<(Option<TextType>, usize), ProgramError> {
    match resolved_type(expression)? {
        SqlType::Char(ty) | SqlType::Varchar(ty) => Ok((Some(ty.text), ty.max_chars as usize * 4)),
        SqlType::Varbinary(ty) | SqlType::Binary(ty) => Ok((None, ty.max_bytes as usize)),
        _ => Err(ProgramError::Unsupported),
    }
}

fn decimal_literal(literal: &BoundLiteral, negative: bool) -> Result<Node, ProgramError> {
    let Some(SqlType::Decimal(ty)) = literal.ty.sql_type(CollationCoercibility::Numeric) else {
        return Err(ProgramError::Unsupported);
    };
    let signed;
    let bytes = if negative {
        signed = [b"-".as_slice(), literal.bytes.as_ref()].concat();
        &signed
    } else {
        literal.bytes.as_ref()
    };
    let value = Decimal::parse_literal(bytes, ty).map_err(scalar::Error::Decimal)?;
    Ok(Node::Constant(Value::Decimal(Arc::new(value))))
}
