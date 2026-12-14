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

use std::collections::BTreeMap;
use std::sync::Arc;

use scalar::{
    BinaryOp, Comparison, Decimal, DivisionByZero, PhysicalExpr, PhysicalExprKind, OverflowPolicy, Truth, Value,
};
use sql_types::{CollationCoercibility, IntegerType, LogicalType, LogicalTypeId, TextCollation, TextType};

use binding::bound::{
    ArithmeticOperator, BoundLiteral, BoundParameter, Comparison as BoundComparison, ComparisonType, ConcatSyntax, BoundExpr, BoundExprType, LiteralForm, LogicalOperator,
    BoundPredicate, RelationId, BoundColumnRef,
};
use sql_types::column::{BINARY_COLLATION};
use sql_types::expression::{NumericFunction, StringEditFunction, StringLengthKind};

#[derive(Debug)]
pub enum LoweringError {
    Unsupported,
    Evaluation(scalar::Error),
}

impl From<scalar::Error> for LoweringError {
    fn from(value: scalar::Error) -> Self {
        Self::Evaluation(value)
    }
}

pub struct Lowering<'a> {
    columns: &'a [u64],
    right_columns: &'a [u64],
    inline_width: Option<usize>,
    parameter_types: BTreeMap<usize, LogicalType>,
}

impl<'a> Lowering<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(columns, &[])
    }

    pub fn join(columns: &'a [u64], right_columns: &'a [u64]) -> Self {
        Self {
            columns,
            right_columns,
            inline_width: None,
            parameter_types: BTreeMap::new(),
        }
    }

    pub(crate) fn inline(width: usize) -> Self {
        Self { inline_width: Some(width), ..Self::new(&[]) }
    }

    pub fn parameter_types(self) -> BTreeMap<usize, LogicalType> {
        self.parameter_types
    }

    fn build(&mut self, kind: PhysicalExprKind) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if let PhysicalExprKind::Parameter { slot, expected: Some(expected_type) } = &kind {
            self.parameter_types.insert(*slot, expected_type.clone());
        }
        Ok(PhysicalExpr::try_new(kind)?)
    }

    pub fn expression(&mut self, expression: &BoundExpr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let node = match expression {
            BoundExpr::Null => PhysicalExprKind::Constant(Value::Null),
            BoundExpr::StatementTimestamp { utc, precision } => PhysicalExprKind::StatementTimestamp {
                utc: *utc, precision: *precision, dates: scalar::DateRepresentation::Epoch,
            },
            BoundExpr::FromUnixTime { seconds, precision } => PhysicalExprKind::FromUnixTime {
                seconds: self.expression(seconds)?, precision: *precision,
            },
            BoundExpr::UnixTimestamp { local, decimal } => PhysicalExprKind::UnixTimestamp {
                local: local.as_deref().map(|value| self.expression(value)).transpose()?,
                decimal: *decimal,
            },
            BoundExpr::TemporalLiteral(literal) if matches!(literal.kind, binding::bound::TemporalKind::DateTime) => {
                let binding::bound::TemporalLiteralValue::Encoded(value) = literal.value else {
                    return Err(LoweringError::Unsupported);
                };
                PhysicalExprKind::Constant(Value::Temporal(scalar::Temporal::DateTime(Some(value))))
            }
            BoundExpr::Cast { value, target: sql_types::cast::CastTarget::Temporal { kind: sql_types::cast::TemporalCastKind::DateTime, scale }, .. } => {
                let precision = scalar::FractionalSecondsPrecision::new(u64::try_from(*scale).map_err(|_| LoweringError::Unsupported)?)
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::CastDateTime { input: self.expression(value)?, precision }
            }
            BoundExpr::Parameter(BoundParameter::Prepare { index, expected }) =>
                PhysicalExprKind::Parameter { slot: *index, expected: expected.clone() },
            BoundExpr::Parameter(BoundParameter::Value { index, .. }) =>
                PhysicalExprKind::Parameter { slot: *index, expected: None },
            BoundExpr::Boolean(value) => PhysicalExprKind::Constant(Truth::from(*value).into()),
            BoundExpr::SignedInteger { value, .. } => PhysicalExprKind::Constant(Value::Signed(*value)),
            BoundExpr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(Value::Unsigned(*value)),
            BoundExpr::Literal(literal)
                if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) =>
            {
                let bytes: Arc<[u8]> = Arc::from(literal.bytes.as_ref());
                let value = if let Some(text) = literal.column_type.logical_type.text_type() {
                    Value::Text(bytes, TextType::utf8mb4(text.collation, CollationCoercibility::Coercible))
                } else if literal.column_type.logical_type.is_binary_string() {
                    Value::Binary(bytes)
                } else {
                    return Err(LoweringError::Unsupported);
                };
                PhysicalExprKind::Constant(value)
            }
            BoundExpr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                decimal_literal(literal, false)?
            }
            BoundExpr::Column(BoundColumnRef::Column(binding::bound::ColumnRef {
                relation: RelationId(0), identity: binding::bound::ColumnIdentity::Output(binding::bound::OutputOrdinal(index)), ..
            })) if self.inline_width.is_some_and(|width| *index < width) => PhysicalExprKind::Input(scalar::InputSlot(*index)),
            BoundExpr::Column(BoundColumnRef::Column(column)) => {
                let (ids, offset) = match column.relation {
                    RelationId(0) => (self.columns, 0),
                    RelationId(1) => (self.right_columns, self.columns.len()),
                    _ => return Err(LoweringError::Unsupported),
                };
                let column_id = column.catalog_id().ok_or(LoweringError::Unsupported)?;
                let index = ids
                    .iter()
                    .position(|&id| id == column_id.0)
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Input(scalar::InputSlot(offset + index))
            }
            BoundExpr::Arithmetic(operation)
                if operation.result_column_type.as_ref().is_some_and(|column_type| {
                    matches!(column_type.id().integer(), Some(IntegerType::Signed(_)))
                }) =>
            {
                let operator = match operation.operator {
                    ArithmeticOperator::Add => BinaryOp::AddSigned,
                    ArithmeticOperator::Subtract => BinaryOp::SubSigned,
                    ArithmeticOperator::Multiply => BinaryOp::MulSigned,
                    ArithmeticOperator::IntegerDivide => BinaryOp::DivSigned(DivisionByZero::Statement),
                    ArithmeticOperator::Modulo => BinaryOp::ModSigned(DivisionByZero::Statement),
                    _ => return Err(LoweringError::Unsupported),
                };
                let left = self.expression(&operation.left)?;
                let right = self.expression(&operation.right)?;
                PhysicalExprKind::Binary(operator, left, right)
            }
            BoundExpr::Negate(operand) => match operand.as_ref() {
                BoundExpr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                    decimal_literal(literal, true)?
                }
                _ => {
                    let zero = PhysicalExpr::constant(Value::Signed(0));
                    let operand = self.expression(operand)?;
                    PhysicalExprKind::Binary(BinaryOp::SubSigned, zero, operand)
                }
            },
            BoundExpr::Numeric { function: NumericFunction::Abs, operands, .. } => {
                let [input] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Absolute { input: self.expression(input)?, result: numeric_function_result(expression)? }
            }
            BoundExpr::Round { operands, .. } => {
                let (input, places) = match operands.as_ref() {
                    [input] => (input, None),
                    [input, places] => (input, Some(self.integer_operand(places)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                PhysicalExprKind::Round { input: self.expression(input)?, places, result: numeric_function_result(expression)? }
            }
            BoundExpr::Collate { value, .. } => {
                let input = self.expression(value)?;
                match string_type(expression)?.0 {
                    Some(target) => PhysicalExprKind::ToUtf8Text { input, target },
                    None => PhysicalExprKind::ToBinary(input),
                }
            }
            BoundExpr::StringEdit {
                function: function @ (StringEditFunction::Charset | StringEditFunction::CollationName), operands, ..
            } => {
                let [arg] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let id = arg.expression_type().map_or(BINARY_COLLATION, |column_type| column_type.collation());
                let name = match (id, *function) {
                    (BINARY_COLLATION, StringEditFunction::Charset) => None,
                    (BINARY_COLLATION, _) => Some(sql_types::column::BINARY_COLLATION_NAME),
                    (_, StringEditFunction::Charset) => {
                        let charset = sql_types::CharacterSet::from_collation_id(id).ok_or(LoweringError::Unsupported)?;
                        Some(charset.sql_name())
                    }
                    _ => {
                        let collation = TextCollation::from_catalog_id(id).ok_or(LoweringError::Unsupported)?;
                        Some(collation.sql_name())
                    }
                };
                let text_type = string_type(expression)?.0.ok_or(LoweringError::Unsupported)?;
                let label = name.map_or(Value::Null, |name| Value::Text(Arc::from(name.as_bytes()), text_type));
                PhysicalExprKind::CollationLabel { input: self.expression(arg)?, label }
            }
            BoundExpr::StringEdit { function: StringEditFunction::ConvertCharset, operands, .. } => {
                let [input, _] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let input = self.expression(input)?;
                match string_type(expression)?.0 {
                    Some(target) => PhysicalExprKind::ConvertUtf8 { input, target },
                    None => PhysicalExprKind::ToBinary(input),
                }
            }
            BoundExpr::StringEdit { function: StringEditFunction::Substring, operands, .. } => {
                let (input, position, length) = match operands.as_ref() {
                    [input, position] => (input, position, None),
                    [input, position, length] => (input, position, Some(self.integer_operand(length)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                let (text_type, _) = string_type(expression)?;
                PhysicalExprKind::Substring {
                    input: self.string_operand(input, text_type)?,
                    position: self.integer_operand(position)?,
                    length,
                    text_type,
                }
            }
            BoundExpr::Concat { syntax: ConcatSyntax::Function(_), operands, .. } => {
                let (text_type, max_bytes) = string_type(expression)?;
                let inputs = operands.iter().map(|input| self.string_operand(input, text_type))
                    .collect::<Result<_, _>>()?;
                PhysicalExprKind::Concat { inputs, text_type, max_bytes }
            }
            BoundExpr::Case(case) if case.operand.is_none() => {
                let target = resolved_type(expression)?;
                super::check_projection(&case.otherwise)?;
                let mut arms = Vec::with_capacity(case.arms.len());
                for [condition, value] in &case.arms {
                    super::check_projection(value)?;
                    let condition = self.expression(condition)?;
                    let value = if target == LogicalType::NULL { self.expression(value)? } else { self.assignment(value, target.clone())? };
                    arms.push((condition, value));
                }
                let otherwise = if target == LogicalType::NULL { None } else { Some(self.assignment(&case.otherwise, target)?) };
                PhysicalExprKind::Case { selector: None, arms, otherwise, text_type: None, fixed_scales: Vec::new() }
            }
            BoundExpr::StringLength { kind, operands, .. } => {
                let [operand] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                match kind {
                    StringLengthKind::Bytes => PhysicalExprKind::ByteLength(self.expression(operand)?),
                    StringLengthKind::Characters => PhysicalExprKind::CharacterLength(self.expression(operand)?),
                    StringLengthKind::Bits => return Err(LoweringError::Unsupported),
                }
            }
            BoundExpr::Predicate(predicate) => return self.predicate(predicate),
            _ => return Err(LoweringError::Unsupported),
        };
        self.build(node)
    }

    fn integer_operand(&mut self, operand: &BoundExpr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        self.assignment(operand, LogicalType::BIGINT)
    }

    fn string_operand(
        &mut self, operand: &BoundExpr, target: Option<TextType>,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = self.expression(operand)?;
        let node = match target {
            Some(target) => PhysicalExprKind::ToUtf8Text { input, target },
            None => PhysicalExprKind::ToBinary(input),
        };
        self.build(node)
    }

    pub fn predicate(&mut self, predicate: &BoundPredicate) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let node = match predicate {
            BoundPredicate::Compare {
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
                PhysicalExprKind::Binary(operation, left, right)
            }
            BoundPredicate::Between { subject, lower, upper, comparison_types, negated } => PhysicalExprKind::Between {
                input: self.expression(subject)?,
                lower: self.expression(lower)?,
                upper: self.expression(upper)?,
                collations: comparison_types.map(ComparisonType::collation),
                fixed_scales: [None, None],
                negated: *negated,
            },
            BoundPredicate::Membership { subject, values, comparison_type, negated } => PhysicalExprKind::In {
                input: self.expression(subject)?,
                members: values.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?,
                collation: comparison_type.collation(),
                fixed_scales: Vec::new(),
                negated: *negated,
            },
            BoundPredicate::NullTest { operand, negated } => {
                let input = self.expression(operand)?;
                if *negated {
                    PhysicalExprKind::IsNotNull(input)
                } else {
                    PhysicalExprKind::IsNull(input)
                }
            }
            BoundPredicate::Logical { operator, operands } => {
                let inputs = operands
                    .iter()
                    .map(|operand| self.expression(operand))
                    .collect::<Result<_, _>>()?;
                match operator {
                    LogicalOperator::And => PhysicalExprKind::And(inputs),
                    LogicalOperator::Or => PhysicalExprKind::Or(inputs),
                    LogicalOperator::Xor => PhysicalExprKind::Xor(inputs),
                }
            }
            BoundPredicate::Not(expression) => PhysicalExprKind::Not(self.expression(expression)?),
            BoundPredicate::Truth(expression) => PhysicalExprKind::Truth(self.expression(expression)?),
            _ => return Err(LoweringError::Unsupported),
        };
        self.build(node)
    }

    pub fn assignment(
        &mut self,
        expression: &BoundExpr,
        target: LogicalType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = self.expression(expression)?;
        self.assign_input(input, target)
    }

    pub(crate) fn constant_assignment(
        &mut self,
        value: Value,
        target: LogicalType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = PhysicalExpr::constant(value);
        self.assign_input(input, target)
    }

    fn assign_input(&mut self, mut input: Arc<PhysicalExpr>, target: LogicalType) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if target.id() == LogicalTypeId::Varbinary {
            input = PhysicalExpr::try_new(PhysicalExprKind::ToBinary(input))?;
        }
        if target.is_integer()
            || matches!(target.id(), LogicalTypeId::Varchar | LogicalTypeId::Char | LogicalTypeId::Varbinary
                | LogicalTypeId::Timestamp | LogicalTypeId::DateTime)
        {
            return self.build(PhysicalExprKind::AssignSqlValue { input, target });
        }
        let assignment = PhysicalExprKind::assignment(input, &target, OverflowPolicy::Error)
            .ok_or(LoweringError::Unsupported)?;
        self.build(assignment)
    }
}

// ABS and ROUND only implement exact arithmetic in the native evaluator.
fn numeric_function_result(expression: &BoundExpr) -> Result<LogicalType, LoweringError> {
    let result = resolved_type(expression)?;
    if result.is_integer() || result.as_decimal().is_some() || result == LogicalType::NULL {
        Ok(result)
    } else {
        Err(LoweringError::Unsupported)
    }
}

fn resolved_type(expression: &BoundExpr) -> Result<LogicalType, LoweringError> {
    match expression.result_type() {
        BoundExprType::Resolved { logical_type, .. } => Ok(logical_type),
        _ => Err(LoweringError::Unsupported),
    }
}

fn string_type(expression: &BoundExpr) -> Result<(Option<TextType>, usize), LoweringError> {
    match resolved_type(expression)? {
        logical_type if let Some(character_type) = logical_type.as_character() => {
            Ok((Some(character_type.text), character_type.max_chars as usize * 4))
        }
        logical_type if let Some(binary_string_type) = logical_type.as_binary() => {
            Ok((None, binary_string_type.max_bytes as usize))
        }
        _ => Err(LoweringError::Unsupported),
    }
}

fn decimal_literal(literal: &BoundLiteral, negative: bool) -> Result<PhysicalExprKind, LoweringError> {
    let Some(decimal_type) = literal
        .column_type
        .logical_type.as_decimal()
    else {
        return Err(LoweringError::Unsupported);
    };
    let signed;
    let bytes = if negative {
        signed = [b"-".as_slice(), literal.bytes.as_ref()].concat();
        &signed
    } else {
        literal.bytes.as_ref()
    };
    let value = Decimal::parse_literal(bytes, decimal_type).map_err(scalar::Error::Decimal)?;
    Ok(PhysicalExprKind::Constant(Value::Decimal(Arc::new(value))))
}
