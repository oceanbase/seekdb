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

use charset::TextCollation;
use scalar::{
    BinaryOp, Decimal, DivisionByZero, OverflowPolicy, PhysicalExpr, PhysicalExprKind, ScalarValue,
    SubstringMode,
};
use sql_types::{IntegerWidth, SqlType, Oid};

use query::{
    ArithmeticOperator, Literal, BoundParameter,
    ComparisonType, ConcatSyntax, Expr, LiteralForm, LogicalOperator, Predicate,
    RelationIndex, ColumnRef, NumericFunction, StringEditFunction, StringLengthKind,
};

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

pub(crate) struct Lowering<'a> {
    inputs: Vec<&'a [u64]>,
    inner_scope: bool,
    inline_width: Option<usize>,
    parameter_types: BTreeMap<usize, SqlType>,
    pub(super) session_calls: usize,
}

impl<'a> Lowering<'a> {
    pub fn new(columns: &'a [u64]) -> Self {
        Self::join(vec![columns])
    }

    pub fn join(inputs: Vec<&'a [u64]>) -> Self {
        Self {
            inputs,
            inner_scope: false,
            inline_width: None,
            parameter_types: BTreeMap::new(),
            session_calls: 0,
        }
    }

    pub(crate) fn inline(width: usize) -> Self {
        Self { inline_width: Some(width), ..Self::new(&[]) }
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
        self.inner_scope = true;
        let predicates = predicates.iter().map(|p| self.predicate(p)).collect::<Result<_, _>>()?;
        let test = match test {
            optimizer::SubqueryTest::Exists { negated } => SubqueryTest::Exists { negated: *negated },
            optimizer::SubqueryTest::Quantified { operator, right, any, .. } => {
                let right = self.expression(right)?;
                let comparison = Self::build(
                    PhysicalExprKind::Binary(
                        BinaryOp::Compare(operator.operation().ok_or(LoweringError::Unsupported)?),
                        left.ok_or(LoweringError::Unsupported)?,
                        right,
                    ),
                    Oid::BOOL.sql_type(),
                )?;
                SubqueryTest::Quantified { comparison, any: *any }
            }
        };
        self.inputs.pop();
        self.inner_scope = false;
        Ok((predicates, test))
    }

    pub fn parameter_types(self) -> BTreeMap<usize, SqlType> {
        self.parameter_types
    }

    fn build(kind: PhysicalExprKind, result_type: SqlType) -> Result<Arc<PhysicalExpr>, LoweringError> {
        Ok(PhysicalExpr::try_new(kind, result_type)?)
    }

    pub fn expression(
        &mut self,
        expression: &Expr,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let result_type = match expression.try_return_type() {
            Some(declaration) => {
                super::check_declaration(declaration)?;
                declaration.clone()
            }
            // The wire protocol decodes an unspecified parameter as text.
            None if matches!(expression, Expr::Parameter(BoundParameter::Prepare { .. })) => {
                Oid::TEXT.sql_type()
            }
            None => SqlType::NULL,
        };
        let node = match expression {
            Expr::Null => PhysicalExprKind::Constant(ScalarValue::NULL),
            Expr::Parameter(BoundParameter::Prepare { index, sql_type }) => {
                if let Some(declaration) = sql_type {
                    self.parameter_types.insert(*index, declaration.clone());
                }
                PhysicalExprKind::Parameter { slot: *index }
            }
            Expr::Parameter(BoundParameter::Value { index, .. }) =>
                PhysicalExprKind::Parameter { slot: *index },
            Expr::Boolean(value) => PhysicalExprKind::Constant(ScalarValue::boolean(*value)),
            Expr::SignedInteger { value, .. } => {
                let width = result_type
                    .integer_width()
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Constant(
                    ScalarValue::signed_integer(width, *value).map_err(scalar::Error::from)?,
                )
            }
            // The parser retains these digits as a u64. PostgreSQL assigns
            // numeric to literals outside bigint range, even within arithmetic.
            Expr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(
                ScalarValue::decimal(Decimal::from_integer(i128::from(*value)))
                    .map_err(scalar::Error::from)?,
            ),
            Expr::Literal(literal)
                if matches!(literal.form, LiteralForm::Text | LiteralForm::Hex) =>
            {
                let value = ScalarValue::from_bytes(&literal.return_type, literal.bytes.as_ref())
                    .map_err(scalar::Error::from)?;
                PhysicalExprKind::Constant(value)
            }
            Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                decimal_literal(literal, false)?
            }
            Expr::Column(ColumnRef::Column(query::Var {
                relation: RelationIndex(0), identity: query::ColumnIdentity::Output(query::OutputOrdinal(index)), ..
            })) if self.inline_width.is_some_and(|width| *index < width) => PhysicalExprKind::Input(scalar::InputSlot(*index)),
            Expr::Column(ColumnRef::Column(column))
            | Expr::OuterColumn { levels: 1, value: ColumnRef::Column(column) } => {
                let outer = matches!(expression, Expr::OuterColumn { .. });
                if outer && !self.inner_scope { return Err(LoweringError::Unsupported); }
                let relation = column.relation.0 + usize::from(self.inner_scope && !outer);
                let ids = self.inputs.get(relation).ok_or(LoweringError::Unsupported)?;
                let offset: usize = self.inputs[..relation].iter().map(|c| c.len()).sum();
                let column_id = column.catalog_id().ok_or(LoweringError::Unsupported)?;
                let index = ids
                    .iter()
                    .position(|&id| id == column_id.0)
                    .ok_or(LoweringError::Unsupported)?;
                PhysicalExprKind::Input(scalar::InputSlot(offset + index))
            }
            Expr::Call { function, operands, return_type, .. } => {
                use ::sql_types::postgres::routines::Implementation;
                match (function.implementation().ok_or(LoweringError::Unsupported)?, operands.as_ref()) {
                    (operation @ (Implementation::Charset | Implementation::CollationName), [argument]) => {
                        let collation = argument.try_return_type().and_then(SqlType::text_collation);
                        let name = if operation == Implementation::Charset {
                            collation.map(|rule| rule.charset().sql_name())
                        } else {
                            Some(collation.map_or("binary", |rule| rule.sql_name()))
                        };
                        let text_type = return_type.text_collation().ok_or(LoweringError::Unsupported)?;
                        let label = name.map(|name| ScalarValue::text(Arc::from(name.as_bytes()), text_type))
                            .transpose().map_err(|_| LoweringError::Unsupported)?.unwrap_or(ScalarValue::NULL);
                        // Evaluate the argument even when its declared type determines the label.
                        PhysicalExprKind::CollationLabel { input: self.expression(argument)?, label }
                    }
                    (Implementation::Arithmetic(op), [left, right]) => {
                        let ty = return_type.builtin().ok_or(LoweringError::Unsupported)?;
                        let mut lhs = self.expression(left)?;
                        let mut rhs = self.expression(right)?;
                        if ty == Oid::FLOAT8 {
                            for (expr, slot) in [(left, &mut lhs), (right, &mut rhs)] {
                                if expr.sql_type().and_then(|t| t.builtin())
                                    == Some(Oid::FLOAT4)
                                {
                                    *slot = Self::build(
                                        PhysicalExprKind::Unary {
                                            input: slot.clone(), function: Implementation::Convert,
                                            source: Oid::FLOAT4, result: return_type.clone(),
                                        },
                                        return_type.clone(),
                                    )?;
                                }
                            }
                        }
                        PhysicalExprKind::Binary(arithmetic(op, ty)?, lhs, rhs)
                    }
                    (Implementation::Substring, [input, position, rest @ ..]) if rest.len() <= 1 => {
                        PhysicalExprKind::Substring {
                            input: self.expression(input)?,
                            position: self.expression(position)?,
                            length: rest.first().map(|length| self.expression(length)).transpose()?,
                            mode: SubstringMode::Postgres,
                        }
                    }
                    (Implementation::Session(function), inputs) => {
                        self.session_calls += 1;
                        PhysicalExprKind::SessionCall {
                            function,
                            inputs: inputs.iter().map(|input| self.expression(input)).collect::<Result<_, _>>()?,
                        }
                    }
                    (Implementation::ConcatValues, inputs) if !inputs.is_empty() => {
                        PhysicalExprKind::ConcatValues(
                            inputs.iter().map(|input| self.expression(input)).collect::<Result<_, _>>()?,
                        )
                    }
                    (Implementation::Concat, [left, right]) => PhysicalExprKind::Concat {
                        inputs: vec![self.expression(left)?,self.expression(right)?],
                        text_type: Some(TextCollation::C),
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
                    (function, [input]) => PhysicalExprKind::Unary {
                        input: self.expression(input)?, function,
                        source: input.sql_type().map_or(Oid::UNKNOWN, |ty| ty.oid()),
                        result: return_type.clone(),
                    },
                    _ => return Err(LoweringError::Unsupported),
                }
            }
            Expr::Arithmetic(operation) if result_type.is_signed_integer() => {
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
                Expr::UnsignedInteger { value, .. } if *value == i64::MIN.unsigned_abs() => {
                    PhysicalExprKind::Constant(ScalarValue::bigint(i64::MIN))
                }
                Expr::UnsignedInteger { value, .. } => PhysicalExprKind::Constant(
                    ScalarValue::decimal(Decimal::from_integer(-i128::from(*value)))
                        .map_err(scalar::Error::from)?,
                ),
                Expr::Literal(literal) if literal.form == LiteralForm::Decimal => {
                    decimal_literal(literal, true)?
                }
                _ => {
                    let zero = PhysicalExpr::constant(ScalarValue::bigint(0), Oid::INT8.sql_type());
                    let operand = self.expression(operand)?;
                    PhysicalExprKind::Binary(BinaryOp::SubSigned, zero, operand)
                }
            },
            Expr::Numeric { function: NumericFunction::Abs, operands, .. } => {
                let [input] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                PhysicalExprKind::Absolute { input: self.expression(input)?, result: numeric_function_result(expression)? }
            }
            Expr::Round { operands, .. } => {
                let (input, places) = match operands.as_ref() {
                    [input] => (input, None),
                    [input, places] => (input, Some(self.integer_operand(places)?)),
                    _ => return Err(LoweringError::Unsupported),
                };
                PhysicalExprKind::Round { input: self.expression(input)?, places, result: numeric_function_result(expression)? }
            }
            Expr::Collate { value, .. } => {
                let input = self.expression(value)?;
                let target = resolved_type(expression)?;
                let collation = target.text_collation().ok_or(LoweringError::Unsupported)?;
                if value.try_return_type().and_then(SqlType::text_collation)
                    .is_some_and(|source| source.charset() != collation.charset()) {
                    return Err(LoweringError::Unsupported);
                }
                PhysicalExprKind::Collate { input, target }
            }
            Expr::StringEdit { function: StringEditFunction::ConvertCharset, operands, .. } => {
                let [input, _] = operands.as_ref() else { return Err(LoweringError::Unsupported) };
                let input = self.expression(input)?;
                match string_type(expression)?.0 {
                    Some(target) => PhysicalExprKind::ConvertCharset { input, target },
                    None => PhysicalExprKind::ToBinary(input),
                }
            }
            Expr::StringEdit { function: StringEditFunction::Substring, operands, .. } => {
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
                    mode: SubstringMode::MySql(text_type),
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
            Expr::Case(case) if case.operand.is_none() => {
                let target = resolved_type(expression)?;
                super::check_projection(&case.otherwise)?;
                let mut arms = Vec::with_capacity(case.arms.len());
                for [condition, value] in &case.arms {
                    super::check_projection(value)?;
                    let condition = self.expression(condition)?;
                    let value = if target == SqlType::NULL || target.is_decimal() {
                        self.expression(value)?
                    } else {
                        self.assignment(value, target.clone())?
                    };
                    arms.push((condition, value));
                }
                let otherwise = if target == SqlType::NULL {
                    None
                } else if target.is_decimal() {
                    Some(self.expression(&case.otherwise)?)
                } else {
                    Some(self.assignment(&case.otherwise, target)?)
                };
                PhysicalExprKind::Case {
                    selector: None,
                    arms,
                    otherwise,
                    text_type: None,
                }
            }
            Expr::StringLength { kind, operands, .. } => {
                let [operand] = operands.as_ref() else {
                    return Err(LoweringError::Unsupported);
                };
                match kind {
                    StringLengthKind::Bytes => {
                        PhysicalExprKind::ByteLength(self.expression(operand)?)
                    }
                    StringLengthKind::Characters => {
                        PhysicalExprKind::CharacterLength(self.expression(operand)?)
                    }
                    StringLengthKind::Bits => return Err(LoweringError::Unsupported),
                }
            }
            Expr::Predicate(predicate) => return self.predicate(predicate),
            _ => return Err(LoweringError::Unsupported),
        };
        // The evaluator shares a signed i64 implementation. Check a narrower
        // result here, before another expression can consume the wide value.
        if matches!(expression, Expr::Arithmetic(_) | Expr::Negate(_)
            | Expr::Numeric { function: NumericFunction::Abs, .. })
            || matches!(expression, Expr::Call { function, .. }
                if matches!(function.implementation(), Some(::sql_types::postgres::routines::Implementation::Arithmetic(_))))
        {
            if let Some(target @ (IntegerWidth::I16 | IntegerWidth::I32)) = result_type.integer_width() {
                let input = Self::build(node, Oid::INT8.sql_type())?;
                return Self::build(
                    PhysicalExprKind::CastInteger { input, target, overflow: OverflowPolicy::Error },
                    result_type,
                );
            }
        }
        Self::build(node, result_type)
    }

    fn integer_operand(&mut self, operand: &Expr) -> Result<Arc<PhysicalExpr>, LoweringError> {
        self.assignment(operand, Oid::INT8.sql_type())
    }

    fn string_operand(
        &mut self,
        operand: &Expr,
        target: Option<TextCollation>,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = self.expression(operand)?;
        match target {
            Some(target) => {
                Self::build(PhysicalExprKind::ToText { input, target }, Oid::TEXT.sql_type())
            }
            None => Self::build(PhysicalExprKind::ToBinary(input), Oid::BYTEA.sql_type()),
        }
    }

    pub fn predicate(&mut self, predicate: &Predicate) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let node = match predicate {
            Predicate::Compare {
                operator,
                comparison_type,
                left,
                right,
            } => {
                let operator = operator.operation().ok_or(LoweringError::Unsupported)?;
                let left = self.expression(left)?;
                let right = self.expression(right)?;
                let operation = match comparison_type {
                    ComparisonType::Value => BinaryOp::Compare(operator),
                    ComparisonType::Text(collation) => BinaryOp::CompareText(operator, *collation),
                };
                PhysicalExprKind::Binary(operation, left, right)
            }
            Predicate::Between { subject, lower, upper, comparison_types, operators, negated } => PhysicalExprKind::Between {
                operators: [
                    operators[0].operation().ok_or(LoweringError::Unsupported)?,
                    operators[1].operation().ok_or(LoweringError::Unsupported)?,
                ],
                input: self.expression(subject)?,
                lower: self.expression(lower)?,
                upper: self.expression(upper)?,
                collations: comparison_types.map(ComparisonType::collation),
                negated: *negated,
            },
            Predicate::Membership { subject, values, comparison_type, operator, negated } => PhysicalExprKind::In {
                operator: operator.operation().ok_or(LoweringError::Unsupported)?,
                input: self.expression(subject)?,
                members: values.iter().map(|value| self.expression(value)).collect::<Result<_, _>>()?,
                collation: comparison_type.collation(),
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
            Predicate::Not(expression) => PhysicalExprKind::Not(self.expression(expression)?),
            Predicate::Truth(expression) => PhysicalExprKind::Truth(self.expression(expression)?),
            _ => return Err(LoweringError::Unsupported),
        };
        Self::build(node, Oid::BOOL.sql_type())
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
        value: ScalarValue,
        target: SqlType,
    ) -> Result<Arc<PhysicalExpr>, LoweringError> {
        let input = PhysicalExpr::constant(value, target.clone());
        self.assign_input(input, target)
    }

    fn assign_input(&mut self, mut input: Arc<PhysicalExpr>, target: SqlType) -> Result<Arc<PhysicalExpr>, LoweringError> {
        super::check_declaration(&target)?;
        if target.is_varbinary() {
            input = Self::build(PhysicalExprKind::ToBinary(input), Oid::BYTEA.sql_type())?;
        }
        if target.is_integer() || target.is_varchar() || target.is_char() || target.is_varbinary() {
            return Self::build(
                PhysicalExprKind::AssignSqlValue { input, target: target.clone() },
                target,
            );
        }
        let assignment = PhysicalExprKind::assignment(input, &target, OverflowPolicy::Error)
            .ok_or(LoweringError::Unsupported)?;
        Self::build(assignment, target)
    }
}

fn arithmetic(
    op: ::sql_types::postgres::routines::Arithmetic,
    ty: Oid,
) -> Result<BinaryOp, LoweringError> {
    use ::sql_types::postgres::routines::Arithmetic::*;
    use scalar::FloatingOperation;
    Ok(match ty {
        Oid::INT2 | Oid::INT4 | Oid::INT8 => match op {
            Add => BinaryOp::AddSigned,
            Subtract => BinaryOp::SubSigned,
            Multiply => BinaryOp::MulSigned,
            Divide => BinaryOp::DivSigned(DivisionByZero::Error),
            Modulo => BinaryOp::ModSigned(DivisionByZero::Error),
        },
        Oid::FLOAT4 | Oid::FLOAT8 => BinaryOp::Floating(match op {
            Add => FloatingOperation::Add,
            Subtract => FloatingOperation::Sub,
            Multiply => FloatingOperation::Mul,
            Divide => FloatingOperation::Div,
            Modulo => return Err(LoweringError::Unsupported),
        }, DivisionByZero::Error),
        Oid::NUMERIC => BinaryOp::Numeric(op),
        _ => return Err(LoweringError::Unsupported),
    })
}

// ABS and ROUND use exact arithmetic for these expression forms.
fn numeric_function_result(expression: &Expr) -> Result<SqlType, LoweringError> {
    let result = resolved_type(expression)?;
    if result.is_integer() || result.decimal_parts().is_some() || result == SqlType::NULL {
        Ok(result)
    } else {
        Err(LoweringError::Unsupported)
    }
}

fn resolved_type(expression: &Expr) -> Result<SqlType, LoweringError> {
    expression
        .try_return_type()
        .cloned()
        .ok_or(LoweringError::Unsupported)
}

fn string_type(expression: &Expr) -> Result<(Option<TextCollation>, usize), LoweringError> {
    match resolved_type(expression)? {
        t if t.max_chars().is_some() || t.binary_width().is_some() => {
            let bytes = t.max_bytes().ok_or(LoweringError::Unsupported)?;
            Ok((t.text_collation(), bytes as usize))
        }
        _ => Err(LoweringError::Unsupported),
    }
}

fn decimal_literal(
    literal: &Literal,
    negative: bool,
) -> Result<PhysicalExprKind, LoweringError> {
    let decimal_type = &literal.return_type;
    let signed;
    let bytes = if negative {
        signed = [b"-".as_slice(), literal.bytes.as_ref()].concat();
        &signed
    } else {
        literal.bytes.as_ref()
    };
    let value = Decimal::parse_literal(bytes, decimal_type).map_err(scalar::Error::Decimal)?;
    Ok(PhysicalExprKind::Constant(
        ScalarValue::decimal_with_type(decimal_type, value).map_err(scalar::Error::from)?,
    ))
}

#[test]
fn postgres_concat_uses_type_output_and_stays_distinct_from_textcat() {
    use query::BoundParameter;
    use sql_types::postgres::{builtins::procedure, routines::routine};
    use executor::plan::{Projection, ProjectionItem};

    let compile = |oid, types: &[Oid]| {
        let operands = types.iter().enumerate().map(|(index, ty)| {
            Expr::Parameter(BoundParameter::Prepare { index, sql_type: Some(ty.sql_type()) })
        }).collect();
        Lowering::new(&[]).expression(&Expr::Call {
            function: routine(oid).unwrap().into(),
            operands,
            return_type: Oid::TEXT.sql_type(),
            nullable: true,
        }).unwrap()
    };
    let text = |value: &str| ScalarValue::text(value.as_bytes().into(), TextCollation::C).unwrap();
    let program = compile(procedure::CONCAT, &[Oid::BOOL, Oid::BOOL, Oid::INT4, Oid::NUMERIC, Oid::TEXT, Oid::BYTEA]);
    let values = [
        ScalarValue::boolean(true), ScalarValue::boolean(false), ScalarValue::integer(-42),
        ScalarValue::decimal(Decimal::from_sql_text(b"1.20").unwrap()).unwrap(),
        text("😀"), ScalarValue::binary([0xab, 0xc0].into()),
    ];
    assert_eq!(program.evaluate_without_row(&values, Default::default()), Ok(text("tf-421.20😀\\xabc0")));

    for (kind, argument, expected) in [
        (Oid::FLOAT4, ScalarValue::float(1e-4), "0.0001"),
        (Oid::FLOAT4, ScalarValue::float(1e-5), "1e-05"),
        (Oid::FLOAT4, ScalarValue::float(1e6), "1e+06"),
        (Oid::FLOAT8, ScalarValue::double(1e15), "1e+15"),
        (Oid::FLOAT8, ScalarValue::double(-0.0), "-0"),
        (Oid::FLOAT8, ScalarValue::double(f64::NEG_INFINITY), "-Infinity"),
        (Oid::FLOAT8, ScalarValue::double(f64::NAN), "NaN"),
    ] {
        let program = compile(procedure::CONCAT, &[kind]);
        assert_eq!(program.evaluate_without_row(&[argument], Default::default()), Ok(text(expected)));
    }

    let calls = [procedure::TEXTCAT, procedure::CONCAT, procedure::TEXTCAT, procedure::CONCAT].map(|oid| compile(oid, &[Oid::TEXT, Oid::TEXT]));
    let columns = vec![sql_types::ColumnDesc::new(Oid::TEXT.sql_type(), true); calls.len()];
    let Projection::Expressions { items, memo_slots } = super::share_projection(calls.into(), &columns).unwrap()
    else { panic!("expected expression projection") };
    let expressions = items.into_iter().map(|item| match item {
        ProjectionItem::Compute { expr, .. } => expr,
        _ => panic!("expected computed call"),
    }).collect::<Vec<_>>();
    for (value, expected) in [(text("A"), text("A")), (ScalarValue::NULL, text(""))] {
        let results = PhysicalExpr::evaluate_projection(
            &expressions, memo_slots, |_, _| unreachable!(), &[value, ScalarValue::NULL], Default::default(),
        ).unwrap();
        assert_eq!(results, [ScalarValue::NULL, expected.clone(), ScalarValue::NULL, expected]);
    }
}
