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
    BinaryOp, Decimal, DivisionByZero, PhysicalExpr, PhysicalExprKind, OverflowPolicy, Truth, Value,
};
use sql_types::{CollationCoercibility, IntegerType, IntegerWidth, SqlType, TextCollation, TextType};

use query::{
    ArithmeticOperator, Literal, BoundParameter, ComparisonType, ConcatSyntax, Expr, ExprType, LiteralForm, LogicalOperator,
    Predicate, ColumnRef,
};
use sql_types::column::{ScalarType, BINARY_COLLATION};
use sql_types::expression::{NumericFunction, StringEditFunction, StringLengthKind};

#[derive(Debug)]
pub enum LoweringError {
    Unsupported,
    Evaluation(scalar::Error),
}

impl From<LoweringError> for error::Error {
    fn from(error: LoweringError) -> Self {
        match error {
            LoweringError::Unsupported => sql_error::unsupported(),
            LoweringError::Evaluation(error) => error.into(),
        }
    }
}

impl From<scalar::Error> for LoweringError {
    fn from(value: scalar::Error) -> Self {
        Self::Evaluation(value)
    }
}

#[derive(Default)]
struct GroupProjection {
    keys: Vec<Expr>,
    inputs: Vec<Expr>,
}

pub(crate) struct Lowering<'a> {
    grouped: Option<GroupProjection>,
    inputs: Vec<&'a [u64]>,
    outer_count: usize,
    scalar_count: usize,
    parameter_types: BTreeMap<usize, sql_types::postgres::TypeRef>,
}

impl<'a> Lowering<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(vec![columns])
    }

    pub fn join(inputs: Vec<&'a [u64]>) -> Self {
        Self { inputs, grouped: None, outer_count: 0, scalar_count: 0, parameter_types: BTreeMap::new() }
    }

    pub(crate) fn correlated(inputs: Vec<&'a [u64]>, outer_count: usize) -> Self {
        let mut lower = Self::join(inputs);
        lower.outer_count = outer_count;
        lower
    }

    pub(crate) fn with_scalars(mut self, count: usize) -> Self {
        self.scalar_count = count;
        self
    }

    pub(crate) fn subquery(
        &mut self, columns: &'a [u64], predicates: &[Predicate], test: &optimizer::SubqueryTest,
    ) -> Result<(Vec<Arc<PhysicalExpr>>, executor::plan::SubqueryTest), LoweringError> {
        use executor::plan::SubqueryTest;
        let left = match test {
            optimizer::SubqueryTest::Quantified { left, .. } => Some(self.expression(left)?),
            _ => None,
        };
        self.inputs.push(columns);
        self.outer_count = 1;
        let membership = self.integer_correlation(predicates, self.inputs[0].len());
        let predicates = predicates.iter().map(|p| self.predicate(p)).collect::<Result<Vec<_>, _>>()?;
        let test = match test {
            optimizer::SubqueryTest::Exists { negated } => SubqueryTest::Exists { negated: *negated, membership },
            optimizer::SubqueryTest::Quantified { operator, right, left: lhs, any } => {
                let integer = |expr: &Expr| {
                    use sql_types::postgres::Builtin::{Int2, Int4, Int8};
                    matches!(expr.logical_type().and_then(|t| t.builtin()), Some(Int2 | Int4 | Int8))
                };
                let independent = predicates.is_empty() && *any && *operator == scalar::Comparison::Eq
                    && integer(lhs) && integer(right);
                let right = match right {
                    Expr::OutputRef { index, .. } if index.0 < columns.len() =>
                        self.build(PhysicalExprKind::Input(scalar::InputSlot(self.inputs[0].len() + index.0)))?,
                    _ => self.expression(right)?,
                };
                let left = left.ok_or(LoweringError::Unsupported)?;
                let membership = if independent {
                    let width = self.inputs[0].len();
                    left.input_slot().zip(right.input_slot()).and_then(|(l, r)| {
                        (l.0 < width && r.0 >= width).then(|| (l, scalar::InputSlot(r.0 - width)))
                    })
                } else {
                    None
                };
                let comparison = self.build(PhysicalExprKind::Binary(BinaryOp::Compare(*operator), left, right))?;
                SubqueryTest::Quantified { comparison, any: *any, membership }
            }
        };
        self.inputs.pop();
        self.outer_count = 0;
        Ok((predicates, test))
    }

    pub fn parameter_types(self) -> BTreeMap<usize, sql_types::postgres::TypeRef> {
        self.parameter_types
    }

    fn build(&mut self, kind: PhysicalExprKind) -> Result<Arc<PhysicalExpr>, LoweringError> {
        Ok(PhysicalExpr::try_new(kind)?)
    }

    /// Lower scalar operations above the aggregate, replacing each group
    /// key or aggregate call by a reference to the corresponding output.
    pub(super) fn group_projection(
        &mut self, keys: Vec<Expr>, targets: &[query::TargetEntry<'_>],
    ) -> Result<(Vec<Expr>, Vec<Arc<PhysicalExpr>>), LoweringError> {
        self.grouped = Some(GroupProjection { keys, inputs: Vec::new() });
        let expressions = targets.iter().map(|t| self.expression(&t.expression))
            .collect::<Result<_, _>>()?;
        let group = self.grouped.take().ok_or(LoweringError::Unsupported)?;
        Ok((group.inputs, expressions))
    }

    pub fn expression(&mut self, expression: &Expr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if let Some(group) = &mut self.grouped {
            if matches!(expression, Expr::Aggregate(_)) || group.keys.contains(expression) {
                let slot = scalar::InputSlot(group.inputs.len());
                group.inputs.push(expression.clone());
                return self.build(PhysicalExprKind::Input(slot));
            }
            if matches!(expression, Expr::Column(_)) {
                return Err(LoweringError::Unsupported);
            }
        }
        let node = match expression {
            Expr::Null => PhysicalExprKind::Constant(Value::Null),
            Expr::StatementTimestamp { utc, precision, .. } => PhysicalExprKind::StatementTimestamp {
                utc: *utc, precision: *precision, dates: scalar::DateRepresentation::Epoch,
            },
            Expr::FromUnixTime { seconds, precision } => PhysicalExprKind::FromUnixTime {
                seconds: self.expression(seconds)?, precision: *precision,
            },
            Expr::UnixTimestamp { local, decimal } => PhysicalExprKind::UnixTimestamp {
                local: local.as_deref().map(|value| self.expression(value)).transpose()?,
                decimal: *decimal,
            },
            Expr::TemporalLiteral(query::BoundTemporalLiteral {
                value: query::TemporalLiteralValue::Invalid(text),
                kind: query::TemporalKind::Date | query::TemporalKind::DateTime,
                ..
            }) => {
                return Err(if scalar::Temporal::field_overflow(text) {
                    scalar::Error::TemporalFieldOverflow
                } else {
                    scalar::Error::InvalidTemporal
                }.into());
            }
            Expr::TemporalLiteral(literal) => {
                let query::TemporalLiteralValue::Encoded(value) = literal.value else {
                    return Err(LoweringError::Unsupported);
                };
                let value = match literal.kind {
                    query::TemporalKind::DateTime => scalar::Temporal::DateTime(Some(value)),
                    query::TemporalKind::Date => scalar::Temporal::Date(Some(value.try_into().map_err(|_| LoweringError::Unsupported)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                PhysicalExprKind::Constant(Value::Temporal(value))
            }
            Expr::Cast { value, target: sql_types::cast::CastTarget::Temporal { kind: sql_types::cast::TemporalCastKind::DateTime, scale }, .. } => {
                let precision = scalar::FractionalSecondsPrecision::new(u64::try_from(*scale).map_err(|_| LoweringError::Unsupported)?)
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::CastDateTime { input: self.expression(value)?, precision }
            }
            Expr::Parameter(BoundParameter::Prepare { index, expected, logical_type }) => {
                if let Some(ty) = logical_type {
                    self.parameter_types.insert(*index, *ty);
                }
                PhysicalExprKind::Parameter { slot: *index, expected: *expected }
            }
            Expr::Parameter(BoundParameter::Value { index, .. }) =>
                PhysicalExprKind::Parameter { slot: *index, expected: None },
            Expr::Boolean(value) => PhysicalExprKind::Constant(Truth::from(*value).into()),
            Expr::SignedInteger { value, .. } => PhysicalExprKind::Constant(Value::Signed(*value)),
            Expr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(Value::Unsigned(*value)),
            Expr::Literal(literal)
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
            Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                decimal_literal(literal, false)?
            }
            Expr::ArrayCall { function: query::ArrayFunction::ElementAt, operands, .. } => {
                let [array, key] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Binary(BinaryOp::ArrayElement(array.logical_type().and_then(|t| t.builtin()).ok_or(LoweringError::Unsupported)?), self.expression(array)?, self.expression(key)?)
            }
            Expr::ArrayCall { function: query::ArrayFunction::Membership, operands, .. } => {
                let [value, array] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Binary(BinaryOp::ArrayMember(array.logical_type().and_then(|ty|ty.builtin()).ok_or(LoweringError::Unsupported)?), self.expression(array)?, self.expression(value)?)
            }
            Expr::Subquery { index, width: 1, .. } if *index < self.scalar_count =>
                PhysicalExprKind::Input(scalar::InputSlot(self.inputs.iter().map(|v|v.len()).sum::<usize>() + index)),
            Expr::Call { function: query::Function::Sql(_), sql: Some(def), operands, .. } => {
                if let Some(inlined) = def.inline(operands) {
                    return self.expression(&inlined);
                }
                let arguments = operands.iter().map(|arg| self.expression(arg)).collect::<Result<_, _>>()?;
                let query::FunctionBody::Expression(expr) = &def.body else {
                    return self.build(PhysicalExprKind::SessionCall {
                        function: sql_types::postgres::routines::SessionFunction::Block { oid: def.oid, strict: def.strict },
                        arguments,
                    });
                };
                let ids: Vec<_> = (1..=def.args.len() as u64).collect();
                PhysicalExprKind::SqlCall {
                    arguments,
                    body: Lowering::new(&ids).expression(expr)?,
                    returns_set: def.returns_set,
                    strict: def.strict,
                    notices: def.notices.iter().map(|n| Ok(scalar::FunctionNotice {
                        parts: n.parts.clone(),
                        arguments: n.arguments.iter().map(|&i| {
                            Ok((i, def.args[i].builtin().ok_or(LoweringError::Unsupported)?))
                        }).collect::<Result<_, LoweringError>>()?,
                    })).collect::<Result<_, LoweringError>>()?,
                }
            }
            Expr::Column(ColumnRef::Column(column))
            | Expr::OuterColumn { levels: 1, value: ColumnRef::Column(column) } => {
                let outer = matches!(expression, Expr::OuterColumn { .. });
                if outer && self.outer_count == 0 {
                    return Err(LoweringError::Unsupported);
                }
                let relation = column.relation.0 + if outer { 0 } else { self.outer_count };
                let ids = self.inputs.get(relation).ok_or(LoweringError::Unsupported)?;
                let offset: usize = self.inputs[..relation].iter().map(|c| c.len()).sum();
                let index = match column.identity {
                    query::ColumnIdentity::Catalog(id) => ids.iter().position(|&slot| slot == id.0),
                    query::ColumnIdentity::Output(query::OutputOrdinal(slot)) if slot < ids.len() => Some(slot),
                    _ => None,
                }.ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Input(scalar::InputSlot(offset + index))
            }
            Expr::Call { function:query::Function::Field(slot),operands,result,.. } => {
                let [input]=operands.as_ref() else {return Err(LoweringError::Unsupported)};
                PhysicalExprKind::Field{input:self.expression(input)?,slot:*slot,ty:*result}
            }
            Expr::Call { function:query::Function::Record | query::Function::WholeRow(_),operands,.. } => {
                PhysicalExprKind::Record{
                    inputs:operands.iter().map(|v|self.expression(v)).collect::<Result<_,_>>()?,
                    types:operands.iter().map(|v|v.logical_type().unwrap_or(sql_types::postgres::Builtin::Text.type_ref())).collect()
                }
            }
            Expr::Call { function, operands, result, .. } => {
                use sql_types::postgres::{Builtin, routines::Implementation};
                match (function.implementation().ok_or(LoweringError::Unsupported)?, operands.as_ref()) {
                    (Implementation::Random, []) => PhysicalExprKind::Random,
                    (Implementation::Random, [min, max]) => PhysicalExprKind::Binary(
                        BinaryOp::RandomInteger, self.expression(min)?, self.expression(max)?,
                    ),
                    (Implementation::ArrayPredicate(op), [a, b]) => {
                        let ty = a.logical_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?;
                        PhysicalExprKind::Binary(
                            BinaryOp::ArrayPredicate(ty, op), self.expression(a)?, self.expression(b)?,
                        )
                    }
                    (Implementation::ArrayConcat, [a,b]) => PhysicalExprKind::Binary(
                        BinaryOp::ArrayConcat(result.builtin().ok_or(LoweringError::Unsupported)?),
                        self.expression(a)?, self.expression(b)?),
                    (Implementation::Session(function), arguments) => PhysicalExprKind::SessionCall {
                        function: match function {
                            sql_types::postgres::routines::SessionFunction::ToJson(_) =>
                                sql_types::postgres::routines::SessionFunction::ToJson(arguments[0].logical_type()),
                            sql_types::postgres::routines::SessionFunction::Unnest(_) =>
                                sql_types::postgres::routines::SessionFunction::Unnest(
                                    arguments[0].logical_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?),
                            _ => function,
                        },
                        arguments: arguments.iter().map(|arg| self.expression(arg)).collect::<Result<_, _>>()?,
                    },
                    (Implementation::Arithmetic(op), [left, right]) => {
                        let ty = result.builtin().ok_or(LoweringError::Unsupported)?;
                        let mut lhs = self.expression(left)?;
                        let mut rhs = self.expression(right)?;
                        if ty == Builtin::Float8 {
                            for (expr, slot) in [(left, &mut lhs), (right, &mut rhs)] {
                                if expr.logical_type() == Some(Builtin::Float4.type_ref()) {
                                    *slot = self.build(PhysicalExprKind::Unary {
                                        input: slot.clone(), function: Implementation::Convert,
                                        source: Builtin::Float4, result: *result,
                                    })?;
                                }
                            }
                        }
                        PhysicalExprKind::Binary(arithmetic(op, ty)?, lhs, rhs)
                    }
                    (Implementation::SerialSequence, [table, column]) => PhysicalExprKind::SerialSequence {
                        table: self.expression(table)?, column: self.expression(column)?,
                    },
                    (Implementation::ViewDefinition, [key, options @ ..]) => PhysicalExprKind::ViewDefinition {
                        input: self.expression(key)?,
                        pretty: options.first().map(|option| self.expression(option)).transpose()?,
                    },
                    (Implementation::Regex { insensitive, negate }, [left, right]) =>
                        PhysicalExprKind::Regex {
                            input: self.expression(left)?, pattern: self.expression(right)?,
                            insensitive, negate, cache: Default::default(),
                        },
                    (Implementation::FormatInteger, [value, template]) => PhysicalExprKind::Binary(
                        BinaryOp::FormatInteger, self.expression(value)?, self.expression(template)?,
                    ),
                    (Implementation::ArrayToString, [array, separator]) =>
                        PhysicalExprKind::Binary(BinaryOp::ArrayToString(array.logical_type().and_then(|ty|ty.builtin()).ok_or(LoweringError::Unsupported)?), self.expression(array)?, self.expression(separator)?),
                    (op @ (Implementation::ArrayUpper | Implementation::ArrayLength), [array, dim]) => {
                        let ty = array.logical_type().and_then(|ty| ty.builtin()).ok_or(LoweringError::Unsupported)?;
                        let op = if matches!(op, Implementation::ArrayLength) {
                            BinaryOp::ArrayLength(ty)
                        } else {
                            BinaryOp::ArrayUpper(ty)
                        };
                        PhysicalExprKind::Binary(op, self.expression(array)?, self.expression(dim)?)
                    }
                    (Implementation::Substring, [input, position, length @ ..]) if length.len() <= 1 =>
                        PhysicalExprKind::Substring {
                            input: self.expression(input)?,
                            position: self.expression(position)?,
                            length: length.first().map(|value| self.expression(value)).transpose()?,
                            text_type: Some(TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Coercible)),
                            standard: true,
                        },
                    (Implementation::Concat | Implementation::ConcatWithCast, [left, right]) => PhysicalExprKind::Concat {
                        inputs: vec![self.expression(left)?,self.expression(right)?],
                        text_type: Some(TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Coercible)),
                        max_bytes: i32::MAX as usize,
                    },
                    (Implementation::Trunc, [number, places]) =>
                        PhysicalExprKind::Binary(BinaryOp::TruncateDecimal, self.expression(number)?, self.expression(places)?),
                    (Implementation::Round, [number, places]) =>
                        PhysicalExprKind::Binary(BinaryOp::RoundDecimal, self.expression(number)?, self.expression(places)?),
                    (Implementation::NullIf(op), [left,right]) =>
                        PhysicalExprKind::Binary(BinaryOp::NullIf(op),self.expression(left)?,self.expression(right)?),
                    (Implementation::Compare(op), [l,r]) =>
                        PhysicalExprKind::Binary(BinaryOp::Compare(op), self.expression(l)?, self.expression(r)?),
                    (Implementation::Convert, [input]) if matches!(result.builtin(), Some(Builtin::Regnamespace | Builtin::Regproc))
                        && input.logical_type().and_then(|ty| ty.builtin()).is_none_or(|ty| ty.category() == "S") =>
                        PhysicalExprKind::SessionCall {
                            function: sql_types::postgres::routines::SessionFunction::ObjectId(result.builtin().unwrap()),
                            arguments: vec![self.expression(input)?],
                        },
                    (Implementation::Convert, [input]) if result.builtin() == Some(Builtin::Text)
                        && matches!(input.logical_type().and_then(|ty| ty.builtin()), Some(Builtin::Regnamespace | Builtin::Regproc | Builtin::Regprocedure | Builtin::Regoperator | Builtin::Regtype)) =>
                        PhysicalExprKind::SessionCall {
                            function: sql_types::postgres::routines::SessionFunction::ObjectName(input.logical_type().unwrap().builtin().unwrap()),
                            arguments: vec![self.expression(input)?],
                        },
                    (function, [input]) => PhysicalExprKind::Unary {
                        input: self.expression(input)?, function,
                        source: input.logical_type().and_then(|ty| ty.builtin()).unwrap_or(Builtin::Text),
                        result: *result,
                    },
                    _ => return Err(LoweringError::Unsupported),
                }
            }
            Expr::Arithmetic(operation)
                if operation.ty.is_some_and(|ty| {
                    matches!(ty.scalar, ScalarType::Integer(IntegerType::Signed(_)))
                }) =>
            {
                let operator = match operation.operator {
                    ArithmeticOperator::Add => BinaryOp::AddSigned,
                    ArithmeticOperator::Subtract => BinaryOp::SubSigned,
                    ArithmeticOperator::Multiply => BinaryOp::MulSigned,
                    ArithmeticOperator::Divide => BinaryOp::DivSigned(DivisionByZero::Error),
                    ArithmeticOperator::IntegerDivide => BinaryOp::DivSigned(DivisionByZero::Statement),
                    ArithmeticOperator::Modulo => BinaryOp::ModSigned(DivisionByZero::Error),
                };
                let left = self.expression(&operation.left)?;
                let right = self.expression(&operation.right)?;
                PhysicalExprKind::Binary(operator, left, right)
            }
            Expr::Negate(operand) => match operand.as_ref() {
                Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                    decimal_literal(literal, true)?
                }
                _ => {
                    let zero = PhysicalExpr::constant(Value::Signed(0));
                    let operand = self.expression(operand)?;
                    PhysicalExprKind::Binary(BinaryOp::SubSigned, zero, operand)
                }
            },
            Expr::Numeric { function: NumericFunction::Abs, operands, .. } => {
                let [input] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Absolute { input: self.expression(input)?, result: resolved_type(expression)? }
            }
            Expr::Round { operands, .. } => {
                let (input, places) = match operands.as_ref() {
                    [input] => (input, None),
                    [input, places] => (input, Some(self.integer_operand(places)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                PhysicalExprKind::Round { input: self.expression(input)?, places, result: resolved_type(expression)? }
            }
            Expr::Collate { value, .. } => {
                let input = self.expression(value)?;
                match string_type(expression)?.0 {
                    Some(target) => PhysicalExprKind::ToUtf8Text { input, target },
                    None => PhysicalExprKind::ToBinary(input),
                }
            }
            Expr::StringEdit { function: StringEditFunction::ConvertCharset, operands, .. } => {
                let [input, _] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let input = self.expression(input)?;
                match string_type(expression)?.0 {
                    Some(target) => PhysicalExprKind::ConvertUtf8 { input, target },
                    None => PhysicalExprKind::ToBinary(input),
                }
            }
            Expr::StringEdit { function: StringEditFunction::Replace, operands, .. } => PhysicalExprKind::SessionCall {
                function: sql_types::postgres::routines::SessionFunction::Replace,
                arguments: operands.iter().map(|arg| self.expression(arg)).collect::<Result<_, _>>()?,
            },
            Expr::StringEdit { function: StringEditFunction::Substring, operands, .. } => {
                let (input, position, length) = match operands.as_ref() {
                    [input, position] => (input, position, None),
                    [input, position, length] => (input, position, Some(self.integer_operand(length)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                let (text_type, _) = string_type(expression)?;
                PhysicalExprKind::Substring {
                    standard: false,
                    input: self.string_operand(input, text_type)?,
                    position: self.integer_operand(position)?,
                    length,
                    text_type,
                }
            }
            Expr::Concat { syntax: ConcatSyntax::Function(_), operands, .. } => {
                let (text_type, max_bytes) = string_type(expression)?;
                let inputs = operands.iter().map(|input| self.string_operand(input, text_type))
                    .collect::<Result<_, _>>()?;
                PhysicalExprKind::Concat { inputs, text_type, max_bytes }
            }
            Expr::Coalesce { operands, .. } => PhysicalExprKind::FirstNonNull {
                inputs: operands.iter().map(|v|self.expression(v)).collect::<Result<_,_>>()?,
                text_type: None,
            },
            Expr::Case(case) => {
                let selector = case.operand.as_ref().map(|operand|
                    self.expression(operand).map(|input| scalar::CaseSelector {
                        input,
                        collation: case.comparison_type.collation(),
                    })
                ).transpose()?;
                let target = resolved_type(expression)?;
                let mut arms = Vec::with_capacity(case.arms.len());
                for [condition, value] in &case.arms {
                    let condition = self.expression(condition)?;
                    let value = if matches!(target, SqlType::Null | SqlType::Decimal(_)) {
                        self.expression(value)?
                    } else { self.assignment(value, target)? };
                    arms.push((condition, value));
                }
                let otherwise = match target {
                    SqlType::Null => None,
                    SqlType::Decimal(_) => Some(self.expression(&case.otherwise)?),
                    _ => Some(self.assignment(&case.otherwise, target)?),
                };
                PhysicalExprKind::Case { selector, arms, otherwise, text_type: None, fixed_scales: Vec::new() }
            }
            Expr::StringLength { kind, operands, .. } => {
                let [operand] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                match kind {
                    StringLengthKind::Bytes => PhysicalExprKind::ByteLength(self.expression(operand)?),
                    StringLengthKind::Characters => PhysicalExprKind::CharacterLength(self.expression(operand)?),
                    StringLengthKind::Bits => return Err(LoweringError::Unsupported),
                }
            }
            Expr::Predicate(predicate) => return self.predicate(predicate),
            _ => return Err(LoweringError::Unsupported),
        };
        let value = self.build(node)?;
        // The evaluator shares a signed i64 implementation. Check a narrower
        // result here, before another expression can consume the wide value.
        if matches!(expression, Expr::Arithmetic(_) | Expr::Negate(_)
            | Expr::Numeric { function: NumericFunction::Abs, .. })
            || matches!(expression, Expr::Call { function, .. }
                if matches!(function.implementation(), Some(sql_types::postgres::routines::Implementation::Arithmetic(_))))
        {
            use sql_types::postgres::Builtin;
            let width = match expression.logical_type().and_then(|ty| ty.builtin()) {
                Some(Builtin::Int2) => IntegerWidth::Bits16,
                Some(Builtin::Int4) => IntegerWidth::Bits32,
                _ => return Ok(value),
            };
            return self.build(PhysicalExprKind::CastInteger {
                input: value,
                target: IntegerType::Signed(width),
                overflow: OverflowPolicy::Error,
            });
        }
        Ok(value)
    }

    fn integer_operand(&mut self, operand: &Expr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        self.assignment(operand, SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)))
    }

    fn string_operand(
        &mut self, operand: &Expr, target: Option<TextType>,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = self.expression(operand)?;
        let node = match target {
            Some(target) => PhysicalExprKind::ToUtf8Text { input, target },
            None => PhysicalExprKind::ToBinary(input),
        };
        self.build(node)
    }

    pub(crate) fn first_integer(
        &mut self, predicates: &[Predicate], target: &Expr, width: usize,
    ) -> Option<executor::plan::ProbeKind> {
        use sql_types::postgres::{Builtin::{Int2, Int4, Int8}, routines::Volatility};
        let [Predicate::Compare { operator: scalar::Comparison::Eq, left, right, .. }] = predicates
            else { return None };
        if ![left, right, target].iter().all(|expr|
            matches!(expr.logical_type().and_then(|t| t.builtin()), Some(Int2 | Int4 | Int8))) {
            return None;
        }
        let (key, column) = if left.references_outer() { (left, right) } else { (right, left) };
        if !key.references_outer() || key.exceeds_volatility(Volatility::Immutable) {
            return None;
        }
        let local = |slot: scalar::InputSlot| slot.0.checked_sub(width).map(scalar::InputSlot);
        let inner = local(self.expression(column).ok()?.input_slot()?)?;
        let output = local(self.expression(target).ok()?.input_slot()?)?;
        let key = self.expression(key).ok()?;
        let mut outside = true;
        key.visit_inputs(&mut |slot| outside &= slot.0 < width);
        outside.then_some(executor::plan::ProbeKind::FirstInteger { key, inner, output })
    }

    pub(crate) fn integer_correlation(&self, predicates: &[Predicate], width: usize)
        -> Option<(scalar::InputSlot, scalar::InputSlot)> {
        use sql_types::postgres::Builtin::{Int2, Int4, Int8};
        let [Predicate::Compare { operator: scalar::Comparison::Eq, left, right, .. }] = predicates
            else { return None };
        if ![left, right].iter().all(|expr| matches!(expr.logical_type().and_then(|t|t.builtin()), Some(Int2 | Int4 | Int8))) {
            return None;
        }
        let mut check = Self::correlated(self.inputs.clone(), self.outer_count);
        let l = check.expression(left).ok()?.input_slot()?;
        let r = check.expression(right).ok()?.input_slot()?;
        let (outer, inner) = if l.0 < width { (l, r) } else { (r, l) };
        (outer.0 < width && inner.0 >= width).then(|| (outer, scalar::InputSlot(inner.0 - width)))
    }

    pub fn predicate(&mut self, predicate: &Predicate) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let compare = |op, ty| match ty {
            ComparisonType::Value => BinaryOp::Compare(op),
            ComparisonType::Text(collation) => BinaryOp::CompareText(op, collation),
        };
        let node = match predicate {
            Predicate::Compare { operator, comparison_type, left, right } => PhysicalExprKind::Binary(
                compare(*operator, *comparison_type),
                self.expression(left)?,
                self.expression(right)?,
            ),
            // PostgreSQL evaluates BETWEEN as two comparisons joined by AND.
            // Share the plan node, not the value of a volatile subject.
            Predicate::Between { subject, lower, upper, comparison_types, operators, negated } => {
                let subject = self.expression(subject)?;
                let lower = self.expression(lower)?;
                let upper = self.expression(upper)?;
                let bounds = PhysicalExprKind::And(vec![
                    self.build(PhysicalExprKind::Binary(
                        compare(operators[0], comparison_types[0]), subject.clone(), lower,
                    ))?,
                    self.build(PhysicalExprKind::Binary(
                        compare(operators[1], comparison_types[1]), subject, upper,
                    ))?,
                ]);
                if *negated { PhysicalExprKind::Not(self.build(bounds)?) } else { bounds }
            }
            Predicate::Membership { subject, values, comparison_type, operator, negated } => PhysicalExprKind::In {
                operator: *operator,
                input: self.expression(subject)?,
                members: values.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?,
                collation: comparison_type.collation(),
                fixed_scales: Vec::new(),
                all: *negated,
            },
            Predicate::NullTest { operand, negated } => {
                let input = self.expression(operand)?;
                if *negated {
                    PhysicalExprKind::IsNotNull(input)
                } else {
                    PhysicalExprKind::IsNull(input)
                }
            }
            Predicate::Logical { operator, operands } => {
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
            Predicate::Exists { query, negated } => {
                let result = self.expression(query)?;
                if *negated { PhysicalExprKind::Not(result) } else { return Ok(result); }
            }
            Predicate::Like([value, pattern, escape]) => {
                let pattern = self.expression(pattern)?;
                let escape = self.expression(escape)?;
                PhysicalExprKind::Regex {
                    input: self.expression(value)?,
                    pattern: self.build(PhysicalExprKind::Binary(BinaryOp::LikePattern, pattern, escape))?,
                    insensitive: false, negate: false, cache: Default::default(),
                }
            }
            Predicate::Not(expression) => PhysicalExprKind::Not(self.expression(expression)?),
            Predicate::Truth(expression) => PhysicalExprKind::Truth(self.expression(expression)?),
            _ => return Err(LoweringError::Unsupported),
        };
        self.build(node)
    }

    pub fn assignment(
        &mut self,
        expression: &Expr,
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

    fn assign_input(&mut self, mut input: Arc<PhysicalExpr>, target: SqlType) -> Result<Arc<PhysicalExpr>, LoweringError> {
        if matches!(target, SqlType::Varbinary(_)) {
            input = PhysicalExpr::try_new(PhysicalExprKind::ToBinary(input))?;
        }
        if matches!(target, SqlType::Integer(_) | SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Varbinary(_)
            | SqlType::Temporal(_))
        {
            return self.build(PhysicalExprKind::AssignSqlValue { input, target });
        }
        let assignment = PhysicalExprKind::assignment(input, target, OverflowPolicy::Error)
            .ok_or(LoweringError::Unsupported)?;
        self.build(assignment)
    }
}

fn arithmetic(
    op: sql_types::postgres::routines::Arithmetic,
    ty: sql_types::postgres::Builtin,
) -> Result<BinaryOp, LoweringError> {
    use sql_types::postgres::{Builtin, routines::Arithmetic::*};
    use scalar::FloatingOperation;
    Ok(match ty {
        Builtin::Int2 | Builtin::Int4 | Builtin::Int8 => match op {
            Add => BinaryOp::AddSigned,
            Subtract => BinaryOp::SubSigned,
            Multiply => BinaryOp::MulSigned,
            Divide => BinaryOp::DivSigned(DivisionByZero::Error),
            Modulo => BinaryOp::ModSigned(DivisionByZero::Error),
        },
        Builtin::Float4 | Builtin::Float8 => BinaryOp::Floating(match op {
            Add => FloatingOperation::Add,
            Subtract => FloatingOperation::Sub,
            Multiply => FloatingOperation::Mul,
            Divide => FloatingOperation::Div,
            Modulo => return Err(LoweringError::Unsupported),
        }, DivisionByZero::Error),
        Builtin::Numeric => BinaryOp::Numeric(op),
        _ => return Err(LoweringError::Unsupported),
    })
}

fn resolved_type(expression: &Expr) -> Result<SqlType, LoweringError> {
    match expression.result_type() {
        ExprType::Resolved { ty, .. } => Ok(ty),
        _ => Err(LoweringError::Unsupported),
    }
}

fn string_type(expression: &Expr) -> Result<(Option<TextType>, usize), LoweringError> {
    match resolved_type(expression)? {
        SqlType::Char(ty) | SqlType::Varchar(ty) => Ok((Some(ty.text), ty.max_chars as usize * 4)),
        SqlType::Varbinary(ty) | SqlType::Binary(ty) => Ok((None, ty.max_bytes as usize)),
        _ => Err(LoweringError::Unsupported),
    }
}

fn decimal_literal(literal: &Literal, negative: bool) -> Result<PhysicalExprKind, LoweringError> {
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
