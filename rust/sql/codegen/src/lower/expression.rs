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
use sql_types::{CollationCoercibility, IntegerType, IntegerWidth, SqlType, TextCollation, TextType};

use bound_statement::{
    ArithmeticOperator, BoundLiteral, BoundParameter, Comparison as BoundComparison, ComparisonType, ConcatSyntax, BoundExpr, BoundExprType, LiteralForm, LogicalOperator,
    BoundPredicate, RelationId, BoundColumnRef,
};
use sql_types::column::{ScalarType, BINARY_COLLATION};
use sql_types::query::FulltextMode;
use sql_types::expression::{JsonDocumentFunction, NumericFunction, StringEditFunction, StringLengthKind};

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
    parameter_types: BTreeMap<usize, SqlType>,
    pub(super) fulltext: Option<Box<BoundExpr>>,
    pub(super) allow_fulltext_lookup: bool,
    pub(super) allow_inserted_value: bool,
    pub(super) fulltext_lookups: Vec<BoundExpr>,
    pub(super) reads_fulltext_score: bool,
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
            fulltext: None,
            allow_fulltext_lookup: false,
            allow_inserted_value: false,
            fulltext_lookups: Vec::new(),
            reads_fulltext_score: false,
        }
    }

    pub(crate) fn inline(width: usize) -> Self {
        Self { inline_width: Some(width), ..Self::new(&[]) }
    }

    pub fn parameter_types(self) -> BTreeMap<usize, SqlType> {
        self.parameter_types
    }

    pub(super) fn fulltext_input(&mut self) -> PhysicalExprKind {
        self.reads_fulltext_score = true;
        PhysicalExprKind::Input(scalar::InputSlot(self.columns.len() + self.right_columns.len()))
    }

    pub(super) fn outer_width(&self) -> usize {
        self.columns.len()
    }

    fn fulltext_score(&mut self, expression: &BoundExpr) -> PhysicalExprKind {
        PhysicalExprKind::Input(scalar::InputSlot(self.fulltext_slot(expression)))
    }

    fn phrase_guard(&mut self, expression: &BoundExpr) -> Result<Option<Arc<PhysicalExpr>>, LoweringError> {
        if phrase(expression) && self.allow_fulltext_lookup && self.fulltext.as_deref() != Some(expression) {
            let slot = self.fulltext_slot(expression) + 1;
            return self.build(PhysicalExprKind::Input(scalar::InputSlot(slot))).map(Some);
        }
        Ok(None)
    }

    fn predicate_operand(&mut self, expression: &BoundExpr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if phrase(expression) && self.allow_fulltext_lookup && self.fulltext.as_deref() != Some(expression) {
            let score = self.fulltext_score(expression);
            return self.build(score);
        }
        self.expression(expression)
    }

    fn boolean_operand(&mut self, expression: &BoundExpr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if phrase(expression) {
            return self.truth(expression);
        }
        self.expression(expression)
    }

    fn truth(&mut self, expression: &BoundExpr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let value = self.predicate_operand(expression)?;
        self.phrase_predicate(PhysicalExprKind::Truth(value), [expression])
    }

    fn fulltext_slot(&mut self, expression: &BoundExpr) -> usize {
        // A filtering scan emits its score before the additional expression slots.
        let selected = self.fulltext.is_some();
        self.reads_fulltext_score |= selected;
        let mut slot = self.columns.len() + self.right_columns.len() + usize::from(selected);
        for lookup in &self.fulltext_lookups {
            if lookup == expression {
                return slot;
            }
            slot += 1 + usize::from(phrase(lookup));
        }
        self.fulltext_lookups.push(expression.clone());
        slot
    }

    fn phrase_predicate<'expr>(
        &mut self, predicate: PhysicalExprKind, operands: impl IntoIterator<Item = &'expr BoundExpr>,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let mut guards = Vec::new();
        for operand in operands {
            if let Some(guard) = self.phrase_guard(operand)? {
                guards.push(guard);
            }
        }
        let predicate = self.build(predicate)?;
        if guards.is_empty() {
            return Ok(predicate);
        }
        guards.push(predicate);
        self.build(PhysicalExprKind::And(guards))
    }

    fn build(&mut self, kind: PhysicalExprKind) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if let PhysicalExprKind::Parameter { slot, expected: Some(ty) } = &kind {
            self.parameter_types.insert(*slot, *ty);
        }
        Ok(PhysicalExpr::try_new(kind)?)
    }

    pub fn expression(&mut self, expression: &BoundExpr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let node = match expression {
            BoundExpr::InsertedValue(column) if self.allow_inserted_value => {
                let id = column.catalog_id().ok_or(LoweringError::Unsupported)?.0;
                let slot = self.columns.iter().position(|column| *column == id)
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Input(scalar::InputSlot(self.columns.len() + slot))
            }
            BoundExpr::MatchAgainst { .. } if self.fulltext.as_deref() == Some(expression) => {
                self.fulltext_input()
            }
            BoundExpr::MatchAgainst { .. } if self.allow_fulltext_lookup => {
                let score = self.fulltext_score(expression);
                if let Some(guard) = self.phrase_guard(expression)? {
                    PhysicalExprKind::Case {
                        selector: None,
                        arms: vec![(guard, self.build(score)?)],
                        otherwise: Some(PhysicalExpr::constant(Value::Float64(0.0))),
                        text_type: None,
                        fixed_scales: Vec::new(),
                    }
                } else {
                    score
                }
            }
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
            BoundExpr::JsonDocument { function: JsonDocumentFunction::Tokenize, operands, .. } => {
                let [input, rest @ ..] = operands.as_ref() else {
                    return Err(scalar::Error::Tokenize(scalar::TokenizeError::ArgumentCount).into());
                };
                if rest.len() > 2 {
                    return Err(scalar::Error::Tokenize(scalar::TokenizeError::ArgumentCount).into());
                }
                PhysicalExprKind::Tokenize {
                    input: self.expression(input)?,
                    parser: rest.first().map(|value| self.expression(value)).transpose()?,
                    options: rest.get(1).map(|value| self.expression(value)).transpose()?,
                }
            }
            BoundExpr::TemporalLiteral(literal) if matches!(literal.kind, bound_statement::TemporalKind::DateTime) => {
                let bound_statement::TemporalLiteralValue::Encoded(value) = literal.value else {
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
                PhysicalExprKind::Parameter { slot: *index, expected: *expected },
            BoundExpr::Parameter(BoundParameter::Value { index, .. }) =>
                PhysicalExprKind::Parameter { slot: *index, expected: None },
            BoundExpr::Boolean(value) => PhysicalExprKind::Constant(Truth::from(*value).into()),
            BoundExpr::SignedInteger { value, .. } => PhysicalExprKind::Constant(Value::Signed(*value)),
            BoundExpr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(Value::Unsigned(*value)),
            BoundExpr::Literal(literal)
                if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) =>
            {
                let bytes: Arc<[u8]> = Arc::from(literal.bytes.as_ref());
                let value = if literal.ty.collation == BINARY_COLLATION {
                    Value::Binary(bytes)
                } else {
                    let collation = TextCollation::from_catalog_id(literal.ty.collation)
                        .ok_or(LoweringError::Unsupported)?;
                    Value::Text(bytes, TextType::utf8mb4(collation, CollationCoercibility::Coercible))
                };
                PhysicalExprKind::Constant(value)
            }
            BoundExpr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                decimal_literal(literal, false)?
            }
            BoundExpr::Column(BoundColumnRef::Column(bound_statement::ColumnRef {
                relation: RelationId(0), identity: bound_statement::ColumnIdentity::Output(bound_statement::OutputOrdinal(index)), ..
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
                if operation.ty.is_some_and(|ty| {
                    matches!(ty.scalar, ScalarType::Integer(IntegerType::Signed(_)))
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
                PhysicalExprKind::Absolute { input: self.expression(input)?, result: resolved_type(expression)? }
            }
            BoundExpr::Round { operands, .. } => {
                let (input, places) = match operands.as_ref() {
                    [input] => (input, None),
                    [input, places] => (input, Some(self.integer_operand(places)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                PhysicalExprKind::Round { input: self.expression(input)?, places, result: resolved_type(expression)? }
            }
            BoundExpr::Collate { value, .. } => {
                let input = self.expression(value)?;
                match string_type(expression)?.0 {
                    Some(target) => PhysicalExprKind::ToUtf8Text { input, target },
                    None => PhysicalExprKind::ToBinary(input),
                }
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
                let mut arms = Vec::with_capacity(case.arms.len());
                for [condition, value] in &case.arms {
                    let condition = self.expression(condition)?;
                    let value = if target == SqlType::Null { self.expression(value)? } else { self.assignment(value, target)? };
                    arms.push((condition, value));
                }
                let otherwise = if target == SqlType::Null { None } else { Some(self.assignment(&case.otherwise, target)?) };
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
        self.assignment(operand, SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)))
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
                let operation = match comparison_type {
                    ComparisonType::Value => BinaryOp::Compare(operator),
                    ComparisonType::Text(collation) => BinaryOp::CompareText(operator, *collation),
                };
                let node = PhysicalExprKind::Binary(operation, self.predicate_operand(left)?, self.predicate_operand(right)?);
                return self.phrase_predicate(node, [left, right]);
            }
            BoundPredicate::Between { subject, lower, upper, comparison_types, negated } => {
                let node = PhysicalExprKind::Between {
                    input: self.predicate_operand(subject)?,
                    lower: self.predicate_operand(lower)?,
                    upper: self.predicate_operand(upper)?,
                    collations: comparison_types.map(ComparisonType::collation),
                    fixed_scales: [None, None],
                    negated: *negated,
                };
                return self.phrase_predicate(node, [subject, lower, upper]);
            }
            BoundPredicate::Membership { subject, values, comparison_type, negated } => {
                let members = if let [value] = values.as_slice() {
                    vec![self.predicate_operand(value)?]
                } else {
                    values.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?
                };
                let node = PhysicalExprKind::In {
                    input: self.predicate_operand(subject)?,
                    members,
                    collation: comparison_type.collation(),
                    fixed_scales: Vec::new(),
                    negated: *negated,
                };
                if let [value] = values.as_slice() {
                    return self.phrase_predicate(node, [subject, value]);
                }
                return self.phrase_predicate(node, [subject]);
            }
            BoundPredicate::NullTest { operand, negated } => {
                let input = self.predicate_operand(operand)?;
                let node = if *negated {
                    PhysicalExprKind::IsNotNull(input)
                } else {
                    PhysicalExprKind::IsNull(input)
                };
                return self.phrase_predicate(node, [operand]);
            }
            BoundPredicate::Logical { operator, operands } => {
                let inputs = operands
                    .iter()
                    .map(|operand| self.boolean_operand(operand))
                    .collect::<Result<_, _>>()?;
                match operator {
                    LogicalOperator::And => PhysicalExprKind::And(inputs),
                    LogicalOperator::Or => PhysicalExprKind::Or(inputs),
                    LogicalOperator::Xor => PhysicalExprKind::Xor(inputs),
                }
            }
            BoundPredicate::Not(expression) => PhysicalExprKind::Not(self.boolean_operand(expression)?),
            BoundPredicate::Truth(expression) => return self.truth(expression),
            _ => return Err(LoweringError::Unsupported),
        };
        self.build(node)
    }

    pub fn assignment(
        &mut self,
        expression: &BoundExpr,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = self.expression(expression)?;
        self.assign_input(input, target)
    }

    pub(crate) fn constant_assignment(
        &mut self,
        value: Value,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = PhysicalExpr::constant(value);
        self.assign_input(input, target)
    }

    pub(super) fn assign_input(&mut self, mut input: Arc<PhysicalExpr>, target: SqlType) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if matches!(target, SqlType::Varbinary(_)) {
            input = PhysicalExpr::try_new(PhysicalExprKind::ToBinary(input))?;
        }
        if matches!(target, SqlType::Integer(_) | SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Varbinary(_)
            | SqlType::Temporal(sql_types::TemporalType::Timestamp(_) | sql_types::TemporalType::DateTime(_)))
        {
            return self.build(PhysicalExprKind::AssignSqlValue { input, target });
        }
        let assignment = PhysicalExprKind::assignment(input, target, OverflowPolicy::Error)
            .ok_or(LoweringError::Unsupported)?;
        self.build(assignment)
    }
}

fn phrase(expression: &BoundExpr) -> bool {
    matches!(expression, BoundExpr::MatchAgainst { mode: FulltextMode::Phrase, .. })
}

fn resolved_type(expression: &BoundExpr) -> Result<SqlType, LoweringError> {
    match expression.result_type() {
        BoundExprType::Resolved { ty, .. } => Ok(ty),
        _ => Err(LoweringError::Unsupported),
    }
}

fn string_type(expression: &BoundExpr) -> Result<(Option<TextType>, usize), LoweringError> {
    match resolved_type(expression)? {
        SqlType::Char(ty) | SqlType::Varchar(ty) => Ok((Some(ty.text), ty.max_chars as usize * 4)),
        SqlType::Varbinary(ty) | SqlType::Binary(ty) => Ok((None, ty.max_bytes as usize)),
        _ => Err(LoweringError::Unsupported),
    }
}

fn decimal_literal(literal: &BoundLiteral, negative: bool) -> Result<PhysicalExprKind, LoweringError> {
    let Some(SqlType::Decimal(ty)) = literal.ty.sql_type(CollationCoercibility::Numeric) else {
        return Err(LoweringError::Unsupported);
    };
    let signed;
    let bytes = if negative {
        signed = [b"-".as_slice(), literal.bytes.as_ref()].concat();
        &signed
    } else {
        literal.bytes.as_ref()
    };
    let value = Decimal::parse_literal(bytes, ty).map_err(scalar::Error::Decimal)?;
    Ok(PhysicalExprKind::Constant(Value::Decimal(Arc::new(value))))
}
